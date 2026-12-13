package bridge

import (
	"context"
	"errors"
	"fmt"
	"hash/fnv"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/agentstream"
	"github.com/DDGRCF/sidekick.server/internal/history"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
	"github.com/fsnotify/fsnotify"
	"google.golang.org/protobuf/proto"
)

// FrameSender sends an L3 protobuf Frame to peerDeviceID.
type FrameSender func(ctx context.Context, peerDeviceID string, frame *sidekickv1.Frame) error

type subKey struct {
	peerID    string
	sessionID string
}

type subEntry struct {
	cancel context.CancelFunc
	stream *liveStreamState
	pty    *ptyAttachment
	// gen identifies this subscription. A re-subscribe used to cancel the old
	// context and start the new goroutines immediately, so the old stream could
	// still be blocked in a send or a parser read while the new one was already
	// emitting — two generations of the same session writing to the same peer,
	// which duplicates messages and interleaves drafts with commits.
	gen  uint64
	wg   sync.WaitGroup
	done chan struct{}
}

// peerHelloState holds what a peer announced in its Hello. `ready` closes once
// the Hello has been processed, so a Subscribe that the dispatcher scheduled
// ahead of the Hello waits for the capability to be known instead of racing it.
// That ordering matters: a phone sends Hello and Subscribe back to back, and the
// dispatcher runs them on different keys.
type peerHelloState struct {
	caps  map[string]bool
	ready chan struct{}
	once  sync.Once
}

// chatSeqState is the per (peer, session) sequencing state. It lives on the
// handler, not on the subscription, so a re-subscribe continues the same
// sequence instead of restarting it — otherwise the phone could not treat a
// lower event_seq as stale without also dropping every event of a new
// generation.
type chatSeqState struct {
	eventSeq uint64
	draftRev uint64
	turnID   string
}

// RemoteHandler dispatches L3 protobuf Frames to Service and manages per-peer stream subscriptions.
type RemoteHandler struct {
	Svc     *Service
	Agent   string
	Send    FrameSender
	Streams *agentstream.Registry

	mu            sync.Mutex
	subs          map[subKey]*subEntry
	lastRemoteIn  map[string]time.Time
	localTyping   map[string]time.Time
	nextEventID   atomic.Uint64
	nextSubGen    atomic.Uint64
	screenIdleDur time.Duration
	dispatcher    *frameDispatcher
	// peerHello records what each peer announced in its Hello. Chat identity
	// (conversation id, turn id, draft revision, event seq) is mandatory: a peer
	// that does not announce chatIdentityCap is refused, never served a
	// transcript it cannot validate.
	peerHello map[string]*peerHelloState
	seqState  map[subKey]*chatSeqState
}

// chatIdentityCap marks a peer that stamps and validates chat identity fields.
const chatIdentityCap = "chat_identity_v2"

// NewRemoteHandler constructs a RemoteHandler for svc.
func NewRemoteHandler(svc *Service, agent string, send FrameSender) *RemoteHandler {
	idle := time.Duration(svc.Cfg.ScreenIdleMs) * time.Millisecond
	if idle <= 0 {
		idle = 300 * time.Millisecond
	}
	return &RemoteHandler{
		Svc:           svc,
		Agent:         agent,
		Send:          send,
		Streams:       agentstream.NewRegistry(),
		subs:          make(map[subKey]*subEntry),
		lastRemoteIn:  make(map[string]time.Time),
		localTyping:   make(map[string]time.Time),
		screenIdleDur: idle,
		dispatcher:    newFrameDispatcher(),
		peerHello:     make(map[string]*peerHelloState),
		seqState:      make(map[subKey]*chatSeqState),
	}
}

// DropPeer cancels all active stream subscriptions for peerID.
func (h *RemoteHandler) DropPeer(peerID string) {
	h.mu.Lock()
	var dropped []*subEntry
	for k, e := range h.subs {
		if k.peerID == peerID {
			e.cancel()
			dropped = append(dropped, e)
			delete(h.subs, k)
		}
	}
	for k := range h.seqState {
		if k.peerID == peerID {
			delete(h.seqState, k)
		}
	}
	delete(h.peerHello, peerID)
	h.mu.Unlock()
	for _, e := range dropped {
		chatTrace("subscribe.drop", "peer", shortID(peerID), "gen", e.gen)
		go func(entry *subEntry) {
			select {
			case <-entry.done:
			case <-time.After(2 * time.Second):
				chatTraceWarn("subscribe.drop.timeout", "peer", shortID(peerID), "gen", entry.gen)
			}
		}(e)
	}
}

// HandleFrame enqueues one incoming L3 Frame from peerID for asynchronous
// processing and returns immediately, keeping the Noise read loop unblocked.
// Frames carrying the same ordering key (per session, per start target, per
// upload) still execute strictly in arrival order; everything else runs
// concurrently. Replies are correlated by reply_to, so completion order does
// not matter. Errors inside the job are reported back to the phone as Error
// frames by processFrame itself, so a panic is the only truly silent failure;
// guard against it taking down the read loop's expectations by recovering here
// and surfacing an internal error.
func (h *RemoteHandler) HandleFrame(ctx context.Context, peerID string, f *sidekickv1.Frame) {
	key := frameOrderKey(f)
	h.dispatcher.Dispatch(key, func() {
		defer func() {
			if r := recover(); r != nil {
				h.replyErr(ctx, peerID, f.Id, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "internal panic", nil))
			}
		}()
		h.processFrame(ctx, peerID, f)
	})
}

func frameTimeout(f *sidekickv1.Frame) time.Duration {
	if f == nil {
		return 0
	}
	switch f.Body.(type) {
	case *sidekickv1.Frame_Subscribe:
		return 0
	case *sidekickv1.Frame_StartSession,
		*sidekickv1.Frame_HandoverSession,
		*sidekickv1.Frame_CompactSession,
		*sidekickv1.Frame_BtwQuery:
		return 120 * time.Second
	case *sidekickv1.Frame_StopSession,
		*sidekickv1.Frame_InterruptTurn,
		*sidekickv1.Frame_SetSessionConfig,
		*sidekickv1.Frame_GetSessionConfig,
		*sidekickv1.Frame_GetAgentDefault,
		*sidekickv1.Frame_SetAgentDefault,
		*sidekickv1.Frame_ClearAgentDefault,
		*sidekickv1.Frame_RespondRuntimeRequest,
		*sidekickv1.Frame_Keys,
		*sidekickv1.Frame_Presence,
		*sidekickv1.Frame_Unsubscribe,
		*sidekickv1.Frame_BrowseHostDirs,
		*sidekickv1.Frame_AddWorkspace:
		return 15 * time.Second
	default:
		return 30 * time.Second
	}
}

// processFrame executes one incoming L3 Frame from peerID.
func (h *RemoteHandler) processFrame(ctx context.Context, peerID string, f *sidekickv1.Frame) {
	reqCtx := ctx
	if timeout := frameTimeout(f); timeout > 0 {
		var cancel context.CancelFunc
		reqCtx, cancel = context.WithTimeout(ctx, timeout)
		defer cancel()
	}

	switch body := f.Body.(type) {
	case *sidekickv1.Frame_Hello:
		caps := make(map[string]bool, len(body.Hello.GetCapabilities()))
		for _, c := range body.Hello.GetCapabilities() {
			caps[c] = true
		}
		h.mu.Lock()
		st := h.peerHello[peerID]
		if st == nil {
			st = &peerHelloState{ready: make(chan struct{})}
			h.peerHello[peerID] = st
		}
		st.caps = caps
		st.once.Do(func() { close(st.ready) })
		h.mu.Unlock()
		chatTrace("hello",
			"peer", shortID(peerID),
			"agent", body.Hello.GetAgent(),
			"capabilities", body.Hello.GetCapabilities(),
			"chatIdentity", caps[chatIdentityCap],
		)
		hello := h.Svc.HelloInfo(h.Agent, func(tool string) bool {
			return h.Svc.History != nil && h.Svc.History.SupportsStructured(tool)
		})
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{Body: &sidekickv1.Frame_Hello{Hello: hello}})

	case *sidekickv1.Frame_ListSessions:
		var sessions []*sidekickv1.Session
		if body.ListSessions.GetQuotasOnly() {
			if h.Svc.Runtime != nil {
				h.Svc.Runtime.WarmCodexQuota()
			}
		} else {
			var err error
			sessions, err = h.Svc.ListSessions(reqCtx)
			if err != nil {
				h.replyErr(ctx, peerID, f.Id, err)
				return
			}
		}
		var quotas map[string]*sidekickv1.QuotaInfo
		if h.Svc.Runtime != nil {
			quotas = h.Svc.Runtime.ToolQuotas()
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Sessions{Sessions: &sidekickv1.ListSessionsResponse{
				Sessions:   sessions,
				ToolQuotas: quotas,
			}},
		})

	case *sidekickv1.Frame_ListHistory:
		req := body.ListHistory
		entries, next, err := h.Svc.ListHistory(reqCtx, req.Tool, req.Cwd, req.Limit, req.PageToken)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_History{History: &sidekickv1.ListHistoryResponse{
				Entries:       entries,
				NextPageToken: next,
			}},
		})

	case *sidekickv1.Frame_GetMessages:
		req := body.GetMessages
		msgs, more, latestSeq, err := h.Svc.GetMessagesPage(reqCtx, req.Tool, req.ConversationId, req.AfterSeq, req.BeforeSeq, req.Limit)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		reset := req.AfterSeq > 0 && len(msgs) == 0 && latestSeq < req.AfterSeq
		if reset {
			chatTraceWarn("history.reset", "peer", shortID(peerID), "req", f.Id, "conv", shortID(req.ConversationId), "after", req.AfterSeq, "latest", latestSeq)
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Messages_{Messages_: &sidekickv1.GetMessagesResponse{
				Messages: msgs,
				HasMore:  more,
				Reset_:   reset,
			}},
		})

	case *sidekickv1.Frame_Subscribe:
		h.handleSubscribe(ctx, peerID, f.Id, body.Subscribe)

	case *sidekickv1.Frame_Unsubscribe:
		h.unsubscribe(peerID, body.Unsubscribe.GetSessionId())
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_Input:
		req := body.Input
		h.markRemoteInput(req.SessionId)
		started := time.Now()
		if req.Submit {
			chatTrace("input.received", "peer", shortID(peerID), "req", f.Id, "sid", shortID(req.SessionId), "bytes", len(req.Text))
		}
		actualSID, err := h.Svc.InputTo(reqCtx, peerID, req.SessionId, req.Text, req.Submit)
		if err != nil {
			chatTraceWarn("input.failed", "peer", shortID(peerID), "req", f.Id, "sid", shortID(req.SessionId), "type", fmt.Sprintf("%T", err))
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)
		chatTrace("input",
			"peer", shortID(peerID),
			"requested", shortID(req.SessionId),
			"actual", shortID(actualSID),
			"submit", req.Submit,
			"req", f.Id, "bytes", len(req.Text), "elapsedMs", time.Since(started).Milliseconds(),
		)
		// The "thinking" draft must reach the peer that is watching the session it
		// addressed, so it stays on the requested id even when the write was
		// redirected to the conversation owner.
		if req.Submit && (h.Svc.Runtime == nil || h.Svc.Runtime.Get(actualSID) == nil) {
			h.beginPromptStreaming(reqCtx, req.SessionId, req.Text)
		}

	case *sidekickv1.Frame_Keys:
		req := body.Keys
		h.markRemoteInput(req.SessionId)
		if err := h.Svc.Keys(reqCtx, peerID, req.SessionId, req.Keys); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_StartSession:
		req := body.StartSession
		sess, err := h.Svc.StartSessionWithOptions(reqCtx, peerID, req, "")
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionStarted{SessionStarted: &sidekickv1.StartSessionResponse{Session: sess}},
		})

	case *sidekickv1.Frame_StopSession:
		if err := h.Svc.StopSession(reqCtx, peerID, body.StopSession.GetSessionId()); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_Presence:
		if body.Presence != nil && body.Presence.SessionId != "" && body.Presence.Typing {
			h.markRemoteInput(body.Presence.SessionId)
		}
		if f.Id > 0 {
			h.replyAck(ctx, peerID, f.Id)
		}

	case *sidekickv1.Frame_GetMedia:
		req := body.GetMedia
		resp, err := h.Svc.GetMedia(peerID, req.GetMediaId(), req.GetOffset(), req.GetLimit())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Media_{Media_: resp},
		})
	case *sidekickv1.Frame_UploadMedia:
		req := body.UploadMedia
		resp, err := h.Svc.UploadMedia(reqCtx, peerID, req)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_UploadMediaResp{UploadMediaResp: resp},
		})
	case *sidekickv1.Frame_HandoverSession:
		req := body.HandoverSession
		resp, err := h.Svc.HandoverSession(reqCtx, peerID, req)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_HandoverSessionResp{HandoverSessionResp: resp},
		})

	case *sidekickv1.Frame_ListFiles:
		req := body.ListFiles
		resp, err := h.Svc.ListFiles(reqCtx, req.GetSessionId(), req.GetCwd(), req.GetQuery(), req.GetLimit())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Files{Files: resp},
		})

	case *sidekickv1.Frame_ListDir:
		req := body.ListDir
		resp, err := h.Svc.ListDir(reqCtx, req.GetSessionId(), req.GetCwd(), req.GetRelPath())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_ListDirResp{ListDirResp: resp},
		})

	case *sidekickv1.Frame_ReadFile:
		req := body.ReadFile
		resp, err := h.Svc.ReadFile(reqCtx, req.GetSessionId(), req.GetCwd(), req.GetRelPath(), req.GetOffset(), req.GetLimit())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_ReadFileResp{ReadFileResp: resp},
		})

	case *sidekickv1.Frame_ListCommands:
		req := body.ListCommands
		resp, err := h.Svc.ListCommands(reqCtx, req.GetSessionId(), req.GetTool(), req.GetCwd())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Commands{Commands: resp},
		})

	case *sidekickv1.Frame_GetSessionConfig:
		cfg, err := h.Svc.GetSessionConfig(reqCtx, body.GetSessionConfig.GetSessionId())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionConfig_{SessionConfig_: cfg},
		})

	case *sidekickv1.Frame_GetAgentDefault:
		resp, err := h.Svc.GetAgentDefault(reqCtx, peerID, body.GetAgentDefault.GetTool())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{Body: &sidekickv1.Frame_AgentDefaultResp{AgentDefaultResp: resp}})

	case *sidekickv1.Frame_SetAgentDefault:
		resp, err := h.Svc.SetAgentDefault(reqCtx, peerID, body.SetAgentDefault)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{Body: &sidekickv1.Frame_AgentDefaultResp{AgentDefaultResp: resp}})

	case *sidekickv1.Frame_ClearAgentDefault:
		resp, err := h.Svc.ClearAgentDefault(reqCtx, peerID, body.ClearAgentDefault)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{Body: &sidekickv1.Frame_AgentDefaultResp{AgentDefaultResp: resp}})

	case *sidekickv1.Frame_SetSessionConfig:
		cfg, err := h.Svc.SetSessionConfig(reqCtx, peerID, body.SetSessionConfig)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionConfig_{SessionConfig_: cfg},
		})

	case *sidekickv1.Frame_RespondRuntimeRequest:
		if err := h.Svc.RespondRuntimeRequest(reqCtx, peerID, body.RespondRuntimeRequest); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_InterruptTurn:
		if err := h.Svc.InterruptTurn(reqCtx, peerID, body.InterruptTurn.GetSessionId()); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_GetWorkspaceContext:
		wc, err := h.Svc.GetWorkspaceContext(reqCtx, body.GetWorkspaceContext)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_WorkspaceContext_{WorkspaceContext_: wc},
		})

	case *sidekickv1.Frame_OpenInNvim:
		resp, err := h.Svc.OpenInNvim(reqCtx, peerID, body.OpenInNvim)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_OpenInNvimResp{OpenInNvimResp: resp},
		})

	case *sidekickv1.Frame_BtwQuery:
		resp, err := h.Svc.BtwQuery(reqCtx, peerID, body.BtwQuery)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_BtwQueryResp{BtwQueryResp: resp},
		})

	case *sidekickv1.Frame_CompactSession:
		resp, err := h.Svc.CompactSession(reqCtx, peerID, body.CompactSession)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_CompactSessionResp{CompactSessionResp: resp},
		})

	case *sidekickv1.Frame_PtyWrite:
		req := body.PtyWrite
		sidStr := strings.TrimSpace(req.GetSessionId())
		if sidStr == "" {
			if f.Id > 0 {
				h.replyErr(ctx, peerID, f.Id, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id required", nil))
			}
			return
		}
		h.markRemoteInput(sidStr)
		att := h.getPtyAttachment(peerID, sidStr)
		if err := att.Write(req.GetData()); err != nil {
			if f.Id > 0 {
				h.replyErr(ctx, peerID, f.Id, err)
			}
			return
		}
		if f.Id > 0 {
			h.replyAck(ctx, peerID, f.Id)
		}

	case *sidekickv1.Frame_PtyResize:
		req := body.PtyResize
		sidStr := strings.TrimSpace(req.GetSessionId())
		if sidStr == "" {
			if f.Id > 0 {
				h.replyErr(ctx, peerID, f.Id, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id required", nil))
			}
			return
		}
		att := h.getPtyAttachment(peerID, sidStr)
		cols, rows, desktopAttached, err := att.Resize(reqCtx, req.GetCols(), req.GetRows(), req.GetForce())
		if err != nil {
			if f.Id > 0 {
				h.replyErr(ctx, peerID, f.Id, err)
			}
			return
		}
		h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
			SessionId: sidStr,
			Kind: &sidekickv1.SessionEvent_PtyOutput{PtyOutput: &sidekickv1.PtyOutput{
				Cols:            cols,
				Rows:            rows,
				AttachedLocally: desktopAttached,
			}},
		})
		if f.Id > 0 {
			h.replyAck(ctx, peerID, f.Id)
		}

	case *sidekickv1.Frame_SwitchToTerminal:
		resp, err := h.Svc.SwitchToTerminal(reqCtx, peerID, body.SwitchToTerminal)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SwitchToTerminalResp{SwitchToTerminalResp: resp},
		})

	case *sidekickv1.Frame_BrowseHostDirs:
		req := body.BrowseHostDirs
		resp, err := h.Svc.BrowseHostDirs(reqCtx, req.GetPath(), req.GetIncludeHidden())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_BrowseHostDirsResp{BrowseHostDirsResp: resp},
		})

	case *sidekickv1.Frame_AddWorkspace:
		resp, err := h.Svc.AddWorkspace(reqCtx, peerID, body.AddWorkspace)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_AddWorkspaceResp{AddWorkspaceResp: resp},
		})
	}
}

func (h *RemoteHandler) markRemoteInput(sid string) {
	h.mu.Lock()
	h.lastRemoteIn[sid] = time.Now()
	h.mu.Unlock()
}

func (h *RemoteHandler) beginPromptStreaming(ctx context.Context, sid, text string) {
	type pendingDraft struct {
		peerID string
		draft  *sidekickv1.StreamingDraft
	}
	var emits []pendingDraft
	h.mu.Lock()
	for k, entry := range h.subs {
		if k.sessionID == sid && entry.stream != nil {
			// Open the turn before emitting: the user prompt that triggered this draft
			// has not been committed yet, so turnID would still hold the previous
			// turn (or be empty) and the phone would drop the draft as stale for the
			// prompt it belongs to. Reusing the current turn when one is already open
			// keeps a re-submitted prompt from resetting the revision mid-turn.
			st := h.seqState[subKey{peerID: k.peerID, sessionID: sid}]
			if st == nil {
				st = &chatSeqState{}
				h.seqState[subKey{peerID: k.peerID, sessionID: sid}] = st
			}
			if st.turnID == "" {
				st.turnID = strconv.FormatUint(st.eventSeq+1, 10)
				st.draftRev = 0
			}
			if emit, d := entry.stream.beginPrompt(text, ""); emit && d != nil {
				emits = append(emits, pendingDraft{peerID: k.peerID, draft: d})
			}
		}
	}
	h.mu.Unlock()
	for _, em := range emits {
		h.sendDraftEvent(ctx, em.peerID, sid, em.draft)
	}
}

func (h *RemoteHandler) advanceTurnSeq(peerID, sid string, seq uint64) {
	if seq == 0 {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	st := h.seqState[subKey{peerID: peerID, sessionID: sid}]
	if st == nil {
		st = &chatSeqState{}
		h.seqState[subKey{peerID: peerID, sessionID: sid}] = st
	}
	cur, _ := strconv.ParseUint(st.turnID, 10, 64)
	if seq > cur {
		st.turnID = strconv.FormatUint(seq, 10)
		st.draftRev = 0
	}
}

func latestRuntimeUserSeq(rtSess runtime.Session) uint64 {
	if rtSess == nil {
		return 0
	}
	if p, ok := rtSess.(interface{ LatestUserSeq() uint64 }); ok {
		return p.LatestUserSeq()
	}
	msgs, _, _ := rtSess.MessagesPage(0, 0, 500)
	for i := len(msgs) - 1; i >= 0; i-- {
		if msgs[i].GetRole() == sidekickv1.Role_ROLE_USER {
			return msgs[i].GetSeq()
		}
	}
	return 0
}

func (h *RemoteHandler) sendDraftEvent(ctx context.Context, peerID, sid string, draft *sidekickv1.StreamingDraft) {
	if draft == nil {
		return
	}
	// Stamp turn id + revision here so every producer (screen prose, agentstream,
	// RPC, beginPrompt) shares one monotonic sequence per (peer, session). The
	// phone drops a draft whose revision went backwards, which is what a draft
	// emitted after its own commit looks like.
	d := proto.Clone(draft).(*sidekickv1.StreamingDraft)
	h.mu.Lock()
	// Lazily create the sequence state. A peer that subscribes and gets a draft
	// before any message event (the "thinking" draft sent straight from an Input
	// request, or the first turn after a reconnect/bridge restart) used to fall
	// into the `!ok` branch, which emitted Revision=0 / TurnId="" — the phone
	// drops unstamped drafts, so streaming text silently disappeared until some
	// message event built the state. Creating it here keeps every draft stamped.
	st := h.seqState[subKey{peerID: peerID, sessionID: sid}]
	if st == nil {
		st = &chatSeqState{}
		h.seqState[subKey{peerID: peerID, sessionID: sid}] = st
	}
	if st.turnID == "" {
		// No turn is open yet (a draft produced before the user message was
		// committed). Stamp a provisional one instead of leaving the field empty:
		// the phone drops a draft without a turn id. The commit of the user prompt
		// replaces it with the real seq and resets the revision.
		st.turnID = strconv.FormatUint(st.eventSeq+1, 10)
		st.draftRev = 0
	}
	st.draftRev++
	d.Revision = st.draftRev
	d.TurnId = st.turnID
	h.mu.Unlock()
	h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
		SessionId: sid,
		Kind:      &sidekickv1.SessionEvent_Draft{Draft: d},
	})
}

func (h *RemoteHandler) sendDialogEvent(ctx context.Context, peerID, sid string, dialog *sidekickv1.InteractiveDialog) {
	if dialog == nil {
		return
	}
	h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
		SessionId: sid,
		Kind:      &sidekickv1.SessionEvent_Dialog{Dialog: dialog},
	})
}

func (h *RemoteHandler) reply(ctx context.Context, peerID string, replyTo uint64, f *sidekickv1.Frame) {
	f.Version = sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2
	f.ReplyTo = replyTo
	if f.Id == 0 && replyTo == 0 {
		f.Id = h.nextEventID.Add(1)
	}
	_ = h.Send(ctx, peerID, f)
}

func (h *RemoteHandler) replyAck(ctx context.Context, peerID string, replyTo uint64) {
	h.reply(ctx, peerID, replyTo, &sidekickv1.Frame{
		Body: &sidekickv1.Frame_Ack{Ack: &sidekickv1.Ack{}},
	})
}

func (h *RemoteHandler) replyErr(ctx context.Context, peerID string, replyTo uint64, err error) {
	code := sidekickv1.ErrorCode_ERROR_CODE_INTERNAL
	msg := err.Error()
	var be *Error
	if errors.As(err, &be) {
		code = be.Code
		msg = be.Message
	}
	h.reply(ctx, peerID, replyTo, &sidekickv1.Frame{
		Body: &sidekickv1.Frame_Error{Error: &sidekickv1.Error{Code: code, Message: msg}},
	})
}

func (h *RemoteHandler) sendEvent(ctx context.Context, peerID string, ev *sidekickv1.SessionEvent) {
	if ev == nil {
		return
	}
	h.mu.Lock()
	ph := h.peerHello[peerID]
	if ph == nil || !ph.caps[chatIdentityCap] {
		h.mu.Unlock()
		chatTraceWarn("event.refused",
			"peer", shortID(peerID),
			"sid", shortID(ev.SessionId),
			"reason", "peer did not announce "+chatIdentityCap,
		)
		return
	}
	st := h.seqState[subKey{peerID: peerID, sessionID: ev.SessionId}]
	if st == nil {
		st = &chatSeqState{}
		h.seqState[subKey{peerID: peerID, sessionID: ev.SessionId}] = st
	}
	st.eventSeq++
	ev.EventSeq = st.eventSeq
	if m := ev.GetMessage(); m != nil && m.GetRole() == sidekickv1.Role_ROLE_USER {
		// A user prompt starts a new turn: drafts before it belong to the
		// previous turn and must not re-open a bubble under the new prompt.
		st.turnID = strconv.FormatUint(m.GetSeq(), 10)
		st.draftRev = 0
	}
	if ev.GetReset_() {
		st.turnID = ""
		st.draftRev = 0
	}
	h.mu.Unlock()
	if m := ev.GetMessage(); m != nil && m.GetConversationId() == "" {
		chatTraceWarn("event.unstamped",
			"peer", shortID(peerID),
			"sid", shortID(ev.SessionId),
			"seq", m.GetSeq(),
			"reason", "message without conversation_id",
		)
		return
	}
	if err := h.Send(ctx, peerID, &sidekickv1.Frame{
		Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2,
		Id:      0, // 0 indicates asynchronous server-initiated event.
		Body:    &sidekickv1.Frame_Event{Event: ev},
	}); err != nil && ctx.Err() == nil {
		chatTraceWarn("event.send_failed", "peer", shortID(peerID), "sid", shortID(ev.SessionId), "event", ev.EventSeq, "seq", ev.GetMessage().GetSeq(), "type", fmt.Sprintf("%T", err))
	}
}

func (h *RemoteHandler) unsubscribe(peerID, sessionID string) {
	key := subKey{peerID: peerID, sessionID: sessionID}
	h.mu.Lock()
	cur, ok := h.subs[key]
	if ok {
		delete(h.subs, key)
	}
	h.mu.Unlock()
	if !ok {
		return
	}
	cur.cancel()
	// Wait for the old generation to stop before the caller starts a new one;
	// otherwise both write to the same peer and the phone sees duplicates and
	// drafts that arrive after their commit.
	select {
	case <-cur.done:
		chatTraceDebug("subscribe.stopped", "peer", shortID(peerID), "sid", shortID(sessionID), "gen", cur.gen)
	case <-time.After(2 * time.Second):
		chatTraceWarn("subscribe.stop.timeout", "peer", shortID(peerID), "sid", shortID(sessionID), "gen", cur.gen)
	}
}

func (h *RemoteHandler) handleSubscribe(ctx context.Context, peerID string, replyTo uint64, req *sidekickv1.SubscribeRequest) {
	if req == nil || req.SessionId == "" {
		h.replyErr(ctx, peerID, replyTo, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id required", nil))
		return
	}
	sidStr := req.SessionId

	wantScreen := false
	wantMessages := false
	wantNotify := false
	wantPty := false
	for _, st := range req.Streams {
		if st == sidekickv1.Stream_STREAM_SCREEN {
			wantScreen = true
		}
		if st == sidekickv1.Stream_STREAM_MESSAGES {
			wantMessages = true
		}
		if st == sidekickv1.Stream_STREAM_NOTIFY {
			wantNotify = true
		}
		if st == sidekickv1.Stream_STREAM_PTY {
			wantPty = true
		}
	}
	// A notify-only subscription is the lightweight background listener mode:
	// lifecycle events (config/running state, runtime requests, metadata, close)
	// without message bodies or streaming drafts. Content streams win when both
	// are requested — the union is just the content stream.
	notifyOnly := wantNotify && !wantMessages && !wantScreen && !wantPty

	// Resolve the session that actually owns this conversation BEFORE touching
	// the previous subscription: input routing already redirects to the owner,
	// and a stream bound to a hidden duplicate produced no messages at all while
	// the reply showed up on the owner's subscription.
	canonical, convID, binding := h.Svc.ResolveStreamTarget(ctx, sidStr)

	h.mu.Lock()
	ph := h.peerHello[peerID]
	h.mu.Unlock()
	if ph != nil {
		// Wait for a Hello that is already in flight: the phone sends it right
		// before Subscribe and the dispatcher may schedule Subscribe first.
		select {
		case <-ph.ready:
		case <-time.After(2 * time.Second):
		}
	}
	h.mu.Lock()
	announced := ph != nil && ph.caps[chatIdentityCap]
	h.mu.Unlock()
	if !announced {
		// No fallback: a peer that cannot validate conversation id, turn id, draft
		// revision and event seq would render another conversation's messages in
		// this transcript. Refuse loudly instead.
		chatTraceWarn("subscribe.refused",
			"peer", shortID(peerID),
			"requested", shortID(sidStr),
			"reason", "peer did not announce "+chatIdentityCap,
		)
		h.replyErr(ctx, peerID, replyTo, newErr(
			sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED,
			"bridge requires "+chatIdentityCap+"; update the app",
			nil,
		))
		return
	}

	h.unsubscribe(peerID, sidStr)
	subCtx, cancel := context.WithCancel(ctx)
	parsedTool := ""
	if parsed, ok := sid.Parse(sidStr); ok {
		parsedTool = parsed.Tool
	}
	ls := &liveStreamState{wantDraft: wantMessages, tool: parsedTool}
	gen := h.nextSubGen.Add(1)
	entry := &subEntry{cancel: cancel, stream: ls, gen: gen, done: make(chan struct{})}
	h.mu.Lock()
	h.subs[subKey{peerID: peerID, sessionID: sidStr}] = entry
	if _, ok := h.seqState[subKey{peerID: peerID, sessionID: sidStr}]; !ok {
		h.seqState[subKey{peerID: peerID, sessionID: sidStr}] = &chatSeqState{}
	}
	h.mu.Unlock()

	chatTrace("subscribe",
		"peer", shortID(peerID),
		"requested", shortID(sidStr),
		"canonical", shortID(canonical),
		"conv", shortID(convID),
		"binding", binding,
		"gen", gen,
		"streams", req.Streams,
		"afterSeq", req.AfterSeq,
		"notifyOnly", notifyOnly,
	)

	h.Svc.auditAction(peerID, "subscribe", sidStr, 0, "", true, "")
	h.replyAck(ctx, peerID, replyTo)

	spawn := func(name string, fn func()) {
		entry.wg.Add(1)
		go func() {
			defer entry.wg.Done()
			defer chatTraceDebug("stream.exit", "sid", shortID(sidStr), "gen", gen, "stream", name)
			fn()
		}()
	}
	closeWhenDone := func() {
		go func() {
			entry.wg.Wait()
			close(entry.done)
		}()
	}

	if h.Svc.Runtime != nil {
		if rtSess := h.Svc.Runtime.Get(canonical); rtSess != nil {
			spawn("rpc", func() {
				h.streamRPCSession(subCtx, peerID, sidStr, rtSess, req.AfterSeq, notifyOnly, req.InitialTailLimit)
			})
			closeWhenDone()
			return
		}
	}

	if wantMessages && req.AfterSeq > 0 {
		h.advanceTurnSeq(peerID, sidStr, req.AfterSeq)
	}
	if wantPty {
		spawn("pty", func() { h.streamPty(subCtx, peerID, sidStr, gen) })
	}
	if wantScreen || wantMessages {
		spawn("screen", func() { h.streamScreen(subCtx, peerID, sidStr, wantScreen, wantMessages, parsedTool, ls) })
	}
	if wantMessages {
		spawn("messages", func() { h.streamMessages(subCtx, peerID, sidStr, canonical, req.AfterSeq, ls) })
	}
	spawn("metadata", func() { h.watchSessionMetadata(subCtx, peerID, sidStr) })
	closeWhenDone()
}

func fnv64(b []byte) uint64 {
	hasher := fnv.New64a()
	_, _ = hasher.Write(b)
	return hasher.Sum64()
}

// streamScreen streams raw PTY/tmux ANSI snapshots for the Terminal tab (when emitScreen)
// and detects secondary interactive TUI popups (e.g. /model, /thinking, permission menus)
// as structured SessionEvent.Dialog events. It NEVER emits Chat Messages or StreamingDrafts.
func (h *RemoteHandler) streamScreen(ctx context.Context, peerID, sid string, emitScreen, detectDialogs bool, tool string, ls *liveStreamState) {
	var revision uint64
	var lastHash uint64
	havePrev := false
	var lastDialogOpen bool
	var lastDialogDigest [32]byte

	// Typewriter streaming / live phase labels for mux sessions: devin renders prose on screen
	// before committing, while antigravity exposes spinner phase labels (Reading/Writing/Working)
	// before transcript.jsonl writes the completed step.
	proseActive := false
	emitProseDraft := func(ansi []byte) {
		if ls == nil {
			return
		}
		switch tool {
		case "devin":
			tail := extractDevinProseTail(string(ansi))
			active := tail.status != ""
			if !active && !proseActive {
				return
			}
			proseActive = active
			var draft *sidekickv1.StreamingDraft
			if active {
				draft = &sidekickv1.StreamingDraft{Active: true, Text: tail.text, Status: tail.status}
			} else {
				draft = &sidekickv1.StreamingDraft{Active: false}
			}
			if emit, d := ls.onAgentDraft(draft); emit && d != nil {
				chatTraceDebug("draft.emit",
					"sid", shortID(sid),
					"source", "screen",
					"tool", tool,
					"active", d.GetActive(),
					"textLen", len(d.GetText()),
					"status", d.GetStatus(),
				)
				h.sendDraftEvent(ctx, peerID, sid, d)
			}
		case "antigravity", "agy":
			status := extractAntigravityLiveStatus(string(ansi))
			active := status != ""
			if !active && !proseActive {
				return
			}
			proseActive = active
			var draft *sidekickv1.StreamingDraft
			if active {
				draft = &sidekickv1.StreamingDraft{Active: true, Status: status}
			} else {
				draft = &sidekickv1.StreamingDraft{Active: false}
			}
			if emit, d := ls.onAgentDraft(draft); emit && d != nil {
				chatTraceDebug("draft.emit",
					"sid", shortID(sid),
					"source", "screen",
					"tool", tool,
					"active", d.GetActive(),
					"status", d.GetStatus(),
				)
				h.sendDraftEvent(ctx, peerID, sid, d)
			}
		}
	}

	var cachedPaneID string
	captureLines := h.Svc.Cfg.MuxDumpLines
	pollDur := h.screenIdleDur
	if !emitScreen {
		if captureLines <= 0 || captureLines > 120 {
			captureLines = 120
		}
		if pollDur < 280*time.Millisecond {
			pollDur = 280 * time.Millisecond
		}
	}

	emitOnce := func() bool {
		capRes, nextPaneID, err := h.Svc.CaptureStreamFast(ctx, sid, captureLines, emitScreen, cachedPaneID)
		if err != nil {
			cachedPaneID = ""
			if errors.Is(err, mux.ErrNotFound) {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Closed{Closed: &sidekickv1.SessionClosed{Reason: "session closed"}},
				})
				return false
			}
			return true
		}
		cachedPaneID = nextPaneID
		sum := fnv64(capRes.ANSI)
		if havePrev && sum == lastHash {
			return true
		}
		if detectDialogs {
			if dlg := DetectInteractiveDialog(tool, capRes.ANSI); dlg != nil && dlg.Open {
				d := dialogProtoDigest(dlg)
				if !lastDialogOpen || d != lastDialogDigest {
					lastDialogOpen = true
					lastDialogDigest = d
					h.sendDialogEvent(ctx, peerID, sid, dlg)
				}
			} else if lastDialogOpen {
				lastDialogOpen = false
				lastDialogDigest = [32]byte{}
				h.sendDialogEvent(ctx, peerID, sid, &sidekickv1.InteractiveDialog{Open: false})
			}
		}
		if havePrev && emitScreen {
			// Approximate local typing presence when screen changes without recent remote input.
			h.mu.Lock()
			lastRem := h.lastRemoteIn[sid]
			lastLoc := h.localTyping[sid]
			isLocal := time.Since(lastRem) > 1500*time.Millisecond
			shouldNotify := isLocal && time.Since(lastLoc) > time.Second
			if shouldNotify {
				h.localTyping[sid] = time.Now()
			}
			h.mu.Unlock()
			if shouldNotify {
				_ = h.Send(ctx, peerID, &sidekickv1.Frame{
					Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2,
					Body: &sidekickv1.Frame_Presence{Presence: &sidekickv1.Presence{
						SessionId: sid,
						Source:    sidekickv1.PresenceSource_PRESENCE_SOURCE_LOCAL,
						Typing:    true,
					}},
				})
			}
		}
		havePrev = true
		lastHash = sum
		if emitScreen {
			revision++
			h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
				SessionId: sid,
				Kind: &sidekickv1.SessionEvent_Screen{Screen: &sidekickv1.Screen{
					Revision:  revision,
					Cols:      capRes.Cols,
					Rows:      capRes.Rows,
					Ansi:      capRes.ANSI,
					CursorRow: capRes.CursorRow,
					CursorCol: capRes.CursorCol,
				}},
			})
		}
		if !lastDialogOpen {
			emitProseDraft(capRes.ANSI)
		}
		return true
	}

	if !emitOnce() {
		return
	}
	ticker := time.NewTicker(pollDur)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			if !emitOnce() {
				return
			}
		}
	}
}

func (h *RemoteHandler) streamMessages(ctx context.Context, peerID, sid, canonical string, afterSeq uint64, ls *liveStreamState) {
	if h.Svc.History == nil {
		return
	}

	subStartedMs := time.Now().UnixMilli()
	var (
		tool          string
		convID        string
		handle        history.Handle
		parser        history.Parser
		foundHandleOk bool
	)

	resolve := func() bool {
		// Read the RAW inventory: a session hidden by de-duplication still owns a
		// pane and a transcript, and resolving through the de-duplicated list made
		// the stream silently never bind while input was redirected to the owner.
		sessions := h.Svc.listSessionsRaw(ctx)
		var sessCwd string
		var matchedSess *sidekickv1.Session
		pick := func(id string) *sidekickv1.Session {
			for _, s := range sessions {
				if s.Id == id {
					return s
				}
			}
			return nil
		}
		matchedSess = pick(canonical)
		if matchedSess == nil && canonical != sid {
			matchedSess = pick(sid)
		}
		if matchedSess != nil {
			tool = matchedSess.Tool
			sessCwd = matchedSess.Cwd
			if matchedSess.Conversation != nil && matchedSess.Conversation.Id != "" {
				convID = matchedSess.Conversation.Id
			}
		}
		if tool == "" || !h.Svc.History.SupportsStructured(tool) {
			return false
		}
		if ls != nil {
			ls.mu.Lock()
			ls.tool = tool
			ls.mu.Unlock()
		}
		// Recency-based guessing is only a fallback for mux/PTY sessions, whose
		// conversation id can only be learned from history files. RPC sessions get an
		// authoritative conversation id from the agent itself during session setup —
		// guessing here would bind the stream to whatever conversation in this cwd was
		// most recently active (e.g. a separate local CLI session), cross-wiring the
		// phone view into a foreign conversation.
		// The guessing window is also capped: since resolve() retries while the
		// stream is open, an unbounded lower-bounded check would let arbitrary later
		// activity in this cwd bind the stream hours or days after subscription.
		// After the deadline the correct binding can still arrive via sidekick state
		// records (written by the local nvim instance), just not via recency guesses.
		guessOpen := time.Now().UnixMilli() < subStartedMs+15*60_000
		if convID == "" && sessCwd != "" && guessOpen && matchedSess.GetBackend() != sidekickv1.Backend_BACKEND_RPC {
			if entries, _, lerr := h.Svc.History.ListHistory(ctx, tool, sessCwd, 5, ""); lerr == nil && len(entries) > 0 {
				cand := entries[0]
				if cand.GetConversation() != nil && cand.GetUpdatedUnixMs() >= subStartedMs-15_000 {
					convID = cand.GetConversation().GetId()
					// Deliberately NOT persisted: a guess that is written into the
					// sticky session->conversation cache survives reconnects and is
					// served back through ListSessions as if it were authoritative,
					// so one wrong guess pins the phone to a foreign conversation
					// until the user restarts the session.
					chatTraceWarn("conv.guess",
						"sid", shortID(sid),
						"canonical", shortID(canonical),
						"conv", shortID(convID),
						"cwd", sessCwd,
						"tool", tool,
						"note", "recency fallback, not persisted",
					)
					if matchedSess != nil {
						matchedSess.Conversation = cand.GetConversation()
						h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
							SessionId: sid,
							Kind:      &sidekickv1.SessionEvent_Updated{Updated: matchedSess},
						})
					}
				}
			}
		}
		if convID == "" {
			return false
		}
		hd, p, ferr := h.Svc.History.Find(ctx, tool, convID)
		if ferr != nil {
			return false
		}
		handle = hd
		parser = p
		chatTrace("conv.bound",
			"peer", shortID(peerID),
			"sid", shortID(sid),
			"canonical", shortID(canonical),
			"tool", tool,
			"conv", shortID(convID),
			"handle", handle.Path,
		)
		return true
	}

	if !resolve() {
		if tool != "" && !h.Svc.History.SupportsStructured(tool) {
			return
		}
		attempts := 0
		waitDur := 350 * time.Millisecond
		timer := time.NewTimer(waitDur)
		defer timer.Stop()
		for !foundHandleOk {
			select {
			case <-ctx.Done():
				return
			case <-timer.C:
				attempts++
				if resolve() {
					foundHandleOk = true
					break
				}
				if tool != "" && !h.Svc.History.SupportsStructured(tool) {
					return
				}
				// Back off polling so idle unbound sessions never spin CPU.
				switch {
				case attempts >= 20:
					waitDur = 3 * time.Second
				case attempts >= 5:
					waitDur = 1500 * time.Millisecond
				}
				timer.Reset(waitDur)
			}
		}
	}

	sentDigests := make(map[uint64][32]byte)
	emitMsg := func(raw *sidekickv1.Message) {
		msg := raw
		if h.Svc.Media != nil {
			if enriched := h.Svc.Media.EnrichMessages(handle.Cwd, []*sidekickv1.Message{msg}); len(enriched) == 1 {
				msg = enriched[0]
			}
		}
		// Tell the phone which transcript this belongs to. A session that was
		// rebound to a new conversation can still receive events from the old
		// stream, and the client can only reject them if the id travels with the
		// message.
		msg = proto.Clone(msg).(*sidekickv1.Message)
		msg.ConversationId = convID
		d := messageProtoDigest(msg)
		if prev, ok := sentDigests[msg.Seq]; ok && prev == d {
			chatTraceDebug("message.dup", "sid", shortID(sid), "seq", msg.Seq)
			return
		}
		if prev, ok := sentDigests[msg.Seq]; ok && prev != d {
			chatTraceWarn("message.seq.rewrite",
				"sid", shortID(sid),
				"conv", shortID(convID),
				"seq", msg.Seq,
				"note", "same seq, different content",
			)
		}
		sentDigests[msg.Seq] = d
		chatTraceDebug("message.emit",
			"peer", shortID(peerID),
			"sid", shortID(sid),
			"conv", shortID(convID),
			"seq", msg.Seq,
			"role", msg.GetRole().String(),
			"parts", len(msg.GetParts()),
			"model", msg.GetModel(),
		)
		h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
			SessionId: sid,
			Kind:      &sidekickv1.SessionEvent_Message{Message: msg},
		})
		if ls != nil {
			if emit, draft := ls.onCommittedMessage(msg); emit && draft != nil {
				h.sendDraftEvent(ctx, peerID, sid, draft)
			}
		}
	}

	// Start the live watch BEFORE the replay snapshot. The previous order read the
	// transcript first and opened the watcher afterwards, so anything appended in
	// between was in neither: absent from the replay, and already inside the
	// watcher's initial baseline. That message never reached the phone until the
	// next GetMessages.
	streams := h.Streams
	if streams == nil {
		streams = agentstream.NewRegistry()
	}
	// Resolve optional provider control path (e.g. Pi's SIDEKICK_PI_SESSION_FILE)
	// so native per-agent adapters can tail sideband token streams alongside transcripts.
	controlPath := h.resolveSessionControlPath(canonical)
	ch, werr := streams.Watch(ctx, tool, agentstream.WatchRequest{
		Handle:      handle,
		Parser:      parser,
		StateDir:    h.Svc.StateDir,
		ControlPath: controlPath,
	})
	if werr != nil {
		chatTraceWarn("watch.failed", "sid", shortID(sid), "conv", shortID(convID), "tool", tool, "err", werr.Error())
		return
	}
	chatTrace("watch.start",
		"peer", shortID(peerID),
		"sid", shortID(sid),
		"conv", shortID(convID),
		"tool", tool,
		"controlPath", controlPath,
		"afterSeq", afterSeq,
	)

	// Seed already-known messages so committed tail won't duplicate in live draft,
	// while sending any new items after afterSeq. Cap unbatched replay when afterSeq == 0
	// so subscribing to a fresh session never bursts hundreds of frames into relayhub.
	const maxStreamInitialReplay = 40
	allMsgs, _, err := parser.Messages(ctx, handle, 0, 0, 500)
	if err == nil {
		tailCutoff := 0
		if afterSeq == 0 && len(allMsgs) > maxStreamInitialReplay {
			tailCutoff = len(allMsgs) - maxStreamInitialReplay
		}
		var lastAssistant *sidekickv1.Message
		emitted := 0
		for idx, m := range allMsgs {
			if m.Seq <= afterSeq || idx < tailCutoff {
				sentDigests[m.Seq] = messageProtoDigest(m)
				if m.Role == sidekickv1.Role_ROLE_ASSISTANT {
					lastAssistant = m
				}
			} else {
				emitMsg(m)
				emitted++
			}
		}
		chatTrace("replay",
			"peer", shortID(peerID),
			"sid", shortID(sid),
			"conv", shortID(convID),
			"total", len(allMsgs),
			"emitted", emitted,
			"tailCutoff", tailCutoff,
			"afterSeq", afterSeq,
			"minSeq", seqOf(allMsgs, true),
			"maxSeq", seqOf(allMsgs, false),
		)
		if ls != nil && lastAssistant != nil && afterSeq > 0 {
			ls.onCommittedMessage(lastAssistant)
		}
	}

	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-ch:
			if !ok {
				chatTraceDebug("watch.closed", "sid", shortID(sid), "conv", shortID(convID))
				return
			}
			if ev.Reset {
				chatTrace("watch.reset", "sid", shortID(sid), "conv", shortID(convID))
				clear(sentDigests)
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Reset_{Reset_: true},
				})
				continue
			}
			if ev.Message != nil {
				emitMsg(ev.Message)
			}
			if ev.Draft != nil && ls != nil {
				if emit, draft := ls.onAgentDraft(ev.Draft); emit && draft != nil {
					chatTraceDebug("draft.emit",
						"sid", shortID(sid),
						"conv", shortID(convID),
						"source", "agentstream",
						"active", draft.GetActive(),
						"textLen", len(draft.GetText()),
						"status", draft.GetStatus(),
					)
					h.sendDraftEvent(ctx, peerID, sid, draft)
				}
			}
		}
	}
}

func (h *RemoteHandler) resolveSessionControlPath(sid string) string {
	if h.Svc == nil || h.Svc.StateDir == "" {
		return ""
	}
	r, ok := state.Read(h.Svc.StateDir, sid)
	if ok && r.Conversation != nil && r.Conversation.Data != nil {
		if p, ok := r.Conversation.Data["control"].(string); ok && p != "" {
			return p
		}
	}
	return ""
}

func (h *RemoteHandler) watchSessionMetadata(ctx context.Context, peerID, sid string) {
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return
	}
	defer func() {
		_ = watcher.Close()
	}()

	watchedDirs := make(map[string]bool)
	addWatchDir := func(dir string) {
		dir = filepath.Clean(dir)
		if dir == "" || dir == "." || watchedDirs[dir] {
			return
		}
		if wErr := watcher.Add(dir); wErr == nil {
			watchedDirs[dir] = true
		}
	}

	var eventsDir string
	if h.Svc.StateDir != "" {
		addWatchDir(h.Svc.StateDir)
		eventsDir = filepath.Clean(filepath.Join(h.Svc.StateDir, "events"))
		addWatchDir(eventsDir)
	}

	var transcriptFile string
	var controlEventsFile string
	refreshDynamicWatchPaths := func() {
		if h.Svc.History != nil {
			if r, ok := state.Read(h.Svc.StateDir, sid); ok && r.Conversation != nil && r.Conversation.ID != "" {
				if handle, _, herr := h.Svc.History.Find(ctx, r.Tool, r.Conversation.ID); herr == nil && handle.Path != "" {
					transcriptFile = filepath.Clean(handle.Path)
					addWatchDir(filepath.Dir(transcriptFile))
				}
			}
		}
		if ctrl := h.resolveSessionControlPath(sid); ctrl != "" {
			controlEventsFile = filepath.Clean(siblingControlFile(ctrl, ".events.jsonl"))
			addWatchDir(filepath.Dir(controlEventsFile))
		}
	}
	refreshDynamicWatchPaths()

	targetFile := filepath.Clean(filepath.Join(h.Svc.StateDir, sid+".json"))
	sessionMetaSig := func(s *sidekickv1.Session) string {
		if s == nil {
			return ""
		}
		return fmt.Sprintf("%d|%s|%s|%s|%v|%s", s.Activity, s.StatusText, s.GetConversation().GetId(), s.Title, s.AttachedLocally, s.LastReplyPreview)
	}
	lastSig := ""
	emitIfChanged := func(force bool) {
		sessions, lerr := h.Svc.ListSessions(ctx)
		if lerr != nil {
			return
		}
		for _, s := range sessions {
			if s.Id == sid {
				sig := sessionMetaSig(s)
				if !force && sig == lastSig {
					return
				}
				lastSig = sig
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Updated{Updated: s},
				})
				return
			}
		}
	}

	// Emit initial authoritative metadata on subscribe so background STREAM_NOTIFY listeners
	// converge immediately without waiting for the next filesystem change or manual refresh.
	emitIfChanged(true)

	safetyTicker := time.NewTicker(5 * time.Second)
	defer safetyTicker.Stop()

	const metadataDebounce = 250 * time.Millisecond
	debounceTimer := time.NewTimer(metadataDebounce)
	if !debounceTimer.Stop() {
		select {
		case <-debounceTimer.C:
		default:
		}
	}
	defer debounceTimer.Stop()
	debounceActive := false
	pendingForce := false
	watchEvents := watcher.Events
	watchErrors := watcher.Errors

	for {
		select {
		case <-ctx.Done():
			return
		case <-safetyTicker.C:
			refreshDynamicWatchPaths()
			emitIfChanged(false)
		case <-debounceTimer.C:
			debounceActive = false
			force := pendingForce
			pendingForce = false
			emitIfChanged(force)
		case _, ok := <-watchErrors:
			if !ok {
				watchErrors = nil
			}
		case ev, ok := <-watchEvents:
			if !ok {
				return
			}
			cleanName := filepath.Clean(ev.Name)
			if eventsDir != "" && cleanName == eventsDir {
				addWatchDir(eventsDir)
			}
			isMetaFile := cleanName == targetFile
			if isMetaFile {
				refreshDynamicWatchPaths()
			}
			isEventFile := eventsDir != "" && filepath.Clean(filepath.Dir(cleanName)) == eventsDir && strings.HasSuffix(cleanName, ".jsonl")
			isTranscriptFile := transcriptFile != "" && cleanName == transcriptFile
			isControlEventFile := controlEventsFile != "" && cleanName == controlEventsFile
			if !isMetaFile && !isEventFile && !isTranscriptFile && !isControlEventFile {
				continue
			}
			if isMetaFile {
				pendingForce = true
			}
			if !debounceActive {
				debounceActive = true
				debounceTimer.Reset(metadataDebounce)
			}
		}
	}
}

func (h *RemoteHandler) streamRPCSession(ctx context.Context, peerID, sid string, rtSess runtime.Session, afterSeq uint64, notifyOnly bool, tail uint32) {
	// Notify-only subscribers are background listeners (phone asleep in a pocket):
	// they need lifecycle signals but must not pay for message bodies or the
	// ~25Hz streaming draft firehose. Asking for the impossible message seq keeps
	// the runtime replay backlog empty so even the initial burst stays small.
	effectiveAfterSeq := afterSeq
	if notifyOnly {
		effectiveAfterSeq = ^uint64(0)
	}
	if !notifyOnly {
		// Re-subscribing with afterSeq skips already-synced user messages, so
		// sendEvent(ROLE_USER) may never run before the active StreamingDraft
		// snapshot is replayed. Seed turnID from the runtime's latest user seq
		// so the phone does not drop the live draft as belonging to an older turn.
		turnSeq := latestRuntimeUserSeq(rtSess)
		if turnSeq == 0 && afterSeq > 0 {
			turnSeq = afterSeq
		}
		h.advanceTurnSeq(peerID, sid, turnSeq)
	}
	var ch <-chan runtime.Event
	if window, ok := rtSess.(interface {
		SubscribeWindow(context.Context, uint64, uint32, bool) <-chan runtime.Event
	}); ok {
		ch = window.SubscribeWindow(ctx, effectiveAfterSeq, tail, notifyOnly)
	} else {
		ch = rtSess.Subscribe(ctx, effectiveAfterSeq)
	}
	var window rpcTraceWindow
	defer window.flush(peerID, sid, "unsubscribe")
	lastNotifyStatus := ""
	var lastNotifyDraftAt time.Time
	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-ch:
			if !ok {
				return
			}
			if ev.Reset {
				chatTrace("rpc.reset", "sid", shortID(sid), "peer", shortID(peerID))
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Reset_{Reset_: true},
				})
			}
			if ev.Config != nil {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_ConfigUpdated{ConfigUpdated: ev.Config},
				})
			}
			if ev.Updated != nil {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Updated{Updated: ev.Updated},
				})
			}
			if ev.Message != nil && !notifyOnly {
				msg := ev.Message
				window.observe(msg)
				if h.Svc.Media != nil {
					if enriched := h.Svc.Media.EnrichMessages(rtSess.Cwd(), []*sidekickv1.Message{msg}); len(enriched) == 1 {
						msg = enriched[0]
					}
				}
				msg = proto.Clone(msg).(*sidekickv1.Message)
				if snap := rtSess.ProtoSession(); snap != nil {
					msg.ConversationId = snap.GetConversation().GetId()
				}
				chatTraceDebug("message.emit",
					"peer", shortID(peerID),
					"sid", shortID(sid),
					"source", "rpc",
					"seq", msg.GetSeq(),
					"role", msg.GetRole().String(),
					"parts", len(msg.GetParts()),
				)
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Message{Message: msg},
				})
			}
			if ev.Draft != nil {
				if !notifyOnly {
					window.drafts++
					if !ev.Draft.Active {
						window.flush(peerID, sid, "idle")
					}
					chatTraceDebug("draft.emit",
						"sid", shortID(sid),
						"source", "rpc",
						"active", ev.Draft.GetActive(),
						"textLen", len(ev.Draft.GetText()),
						"status", ev.Draft.GetStatus(),
					)
					h.sendDraftEvent(ctx, peerID, sid, ev.Draft)
				} else if ev.Draft.Active {
					st := strings.TrimSpace(ev.Draft.Status)
					if st != "" && st != lastNotifyStatus && time.Since(lastNotifyDraftAt) >= time.Second {
						lastNotifyStatus = st
						lastNotifyDraftAt = time.Now()
						if snap := rtSess.ProtoSession(); snap != nil {
							snap.Activity = sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING
							snap.StatusText = st
							h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
								SessionId: sid,
								Kind:      &sidekickv1.SessionEvent_Updated{Updated: snap},
							})
						}
					}
				} else {
					lastNotifyStatus = ""
				}
			}
			if ev.Request != nil {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_RuntimeRequest{RuntimeRequest: ev.Request},
				})
			}
			if ev.Closed != nil {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Closed{Closed: ev.Closed},
				})
				return
			}
		}
	}
}
