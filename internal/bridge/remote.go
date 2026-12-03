package bridge

import (
	"context"
	"errors"
	"fmt"
	"hash/fnv"
	"path/filepath"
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
	screenIdleDur time.Duration
	dispatcher    *frameDispatcher
}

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
	}
}

// DropPeer cancels all active stream subscriptions for peerID.
func (h *RemoteHandler) DropPeer(peerID string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	for k, e := range h.subs {
		if k.peerID == peerID {
			e.cancel()
			delete(h.subs, k)
		}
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

// processFrame executes one incoming L3 Frame from peerID.
func (h *RemoteHandler) processFrame(ctx context.Context, peerID string, f *sidekickv1.Frame) {
	switch body := f.Body.(type) {
	case *sidekickv1.Frame_Hello:
		hello := h.Svc.HelloInfo(h.Agent, func(tool string) bool {
			return h.Svc.History != nil && h.Svc.History.SupportsStructured(tool)
		})
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{Body: &sidekickv1.Frame_Hello{Hello: hello}})

	case *sidekickv1.Frame_ListSessions:
		sessions, err := h.Svc.ListSessions(ctx)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Sessions{Sessions: &sidekickv1.ListSessionsResponse{Sessions: sessions}},
		})

	case *sidekickv1.Frame_ListHistory:
		req := body.ListHistory
		entries, next, err := h.Svc.ListHistory(ctx, req.Tool, req.Cwd, req.Limit, req.PageToken)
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
		msgs, more, latestSeq, err := h.Svc.GetMessagesPage(ctx, req.Tool, req.ConversationId, req.AfterSeq, req.BeforeSeq, req.Limit)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		reset := req.AfterSeq > 0 && len(msgs) == 0 && latestSeq < req.AfterSeq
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
		if err := h.Svc.Input(ctx, peerID, req.SessionId, req.Text, req.Submit); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)
		if req.Submit && (h.Svc.Runtime == nil || h.Svc.Runtime.Get(req.SessionId) == nil) {
			h.beginPromptStreaming(ctx, req.SessionId, req.Text)
		}

	case *sidekickv1.Frame_Keys:
		req := body.Keys
		h.markRemoteInput(req.SessionId)
		if err := h.Svc.Keys(ctx, peerID, req.SessionId, req.Keys); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_StartSession:
		req := body.StartSession
		sess, err := h.Svc.StartSession(ctx, peerID, req.Tool, req.Cwd, req.ResumeConversationId, "", req.GetAttachExisting())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionStarted{SessionStarted: &sidekickv1.StartSessionResponse{Session: sess}},
		})

	case *sidekickv1.Frame_StopSession:
		if err := h.Svc.StopSession(ctx, peerID, body.StopSession.GetSessionId()); err != nil {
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
		resp, err := h.Svc.UploadMedia(ctx, peerID, req)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_UploadMediaResp{UploadMediaResp: resp},
		})
	case *sidekickv1.Frame_HandoverSession:
		req := body.HandoverSession
		resp, err := h.Svc.HandoverSession(ctx, peerID, req)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_HandoverSessionResp{HandoverSessionResp: resp},
		})

	case *sidekickv1.Frame_ListFiles:
		req := body.ListFiles
		resp, err := h.Svc.ListFiles(ctx, req.GetSessionId(), req.GetCwd(), req.GetQuery(), req.GetLimit())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Files{Files: resp},
		})

	case *sidekickv1.Frame_ListCommands:
		req := body.ListCommands
		resp, err := h.Svc.ListCommands(ctx, req.GetSessionId(), req.GetTool(), req.GetCwd())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_Commands{Commands: resp},
		})

	case *sidekickv1.Frame_GetSessionConfig:
		cfg, err := h.Svc.GetSessionConfig(ctx, body.GetSessionConfig.GetSessionId())
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionConfig_{SessionConfig_: cfg},
		})

	case *sidekickv1.Frame_SetSessionConfig:
		cfg, err := h.Svc.SetSessionConfig(ctx, peerID, body.SetSessionConfig)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_SessionConfig_{SessionConfig_: cfg},
		})

	case *sidekickv1.Frame_RespondRuntimeRequest:
		if err := h.Svc.RespondRuntimeRequest(ctx, peerID, body.RespondRuntimeRequest); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_InterruptTurn:
		if err := h.Svc.InterruptTurn(ctx, peerID, body.InterruptTurn.GetSessionId()); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

	case *sidekickv1.Frame_GetWorkspaceContext:
		wc, err := h.Svc.GetWorkspaceContext(ctx, body.GetWorkspaceContext)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_WorkspaceContext_{WorkspaceContext_: wc},
		})

	case *sidekickv1.Frame_OpenInNvim:
		resp, err := h.Svc.OpenInNvim(ctx, peerID, body.OpenInNvim)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.reply(ctx, peerID, f.Id, &sidekickv1.Frame{
			Body: &sidekickv1.Frame_OpenInNvimResp{OpenInNvimResp: resp},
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

func (h *RemoteHandler) sendDraftEvent(ctx context.Context, peerID, sid string, draft *sidekickv1.StreamingDraft) {
	if draft == nil {
		return
	}
	h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
		SessionId: sid,
		Kind:      &sidekickv1.SessionEvent_Draft{Draft: draft},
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
	f.Version = sidekickv1.ProtocolVersion_PROTOCOL_VERSION_1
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
	_ = h.Send(ctx, peerID, &sidekickv1.Frame{
		Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_1,
		Id:      0, // 0 indicates asynchronous server-initiated event.
		Body:    &sidekickv1.Frame_Event{Event: ev},
	})
}

func (h *RemoteHandler) unsubscribe(peerID, sessionID string) {
	key := subKey{peerID: peerID, sessionID: sessionID}
	h.mu.Lock()
	if cur, ok := h.subs[key]; ok {
		cur.cancel()
		delete(h.subs, key)
	}
	h.mu.Unlock()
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
	}
	// A notify-only subscription is the lightweight background listener mode:
	// lifecycle events (config/running state, runtime requests, metadata, close)
	// without message bodies or streaming drafts. Content streams win when both
	// are requested — the union is just the content stream.
	notifyOnly := wantNotify && !wantMessages && !wantScreen

	h.unsubscribe(peerID, sidStr)
	subCtx, cancel := context.WithCancel(ctx)
	parsedTool := ""
	if parsed, ok := sid.Parse(sidStr); ok {
		parsedTool = parsed.Tool
	}
	ls := &liveStreamState{wantDraft: wantMessages, tool: parsedTool}
	h.mu.Lock()
	h.subs[subKey{peerID: peerID, sessionID: sidStr}] = &subEntry{cancel: cancel, stream: ls}
	h.mu.Unlock()

	h.Svc.auditAction(peerID, "subscribe", sidStr, 0, "", true, "")
	h.replyAck(ctx, peerID, replyTo)

	if h.Svc.Runtime != nil {
		if rtSess := h.Svc.Runtime.Get(sidStr); rtSess != nil {
			go h.streamRPCSession(subCtx, peerID, sidStr, rtSess, req.AfterSeq, notifyOnly)
			return
		}
	}

	if wantScreen || wantMessages {
		go h.streamScreen(subCtx, peerID, sidStr, wantScreen, wantMessages, parsedTool, ls)
	}
	if wantMessages {
		go h.streamMessages(subCtx, peerID, sidStr, req.AfterSeq, ls)
	}
	go h.watchSessionMetadata(subCtx, peerID, sidStr)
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
					Version: sidekickv1.ProtocolVersion_PROTOCOL_VERSION_1,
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

func (h *RemoteHandler) streamMessages(ctx context.Context, peerID, sid string, afterSeq uint64, ls *liveStreamState) {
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
		sessions, err := h.Svc.ListSessions(ctx)
		if err != nil {
			return false
		}
		var sessCwd string
		var matchedSess *sidekickv1.Session
		for _, s := range sessions {
			if s.Id == sid {
				matchedSess = s
				tool = s.Tool
				sessCwd = s.Cwd
				if s.Conversation != nil && s.Conversation.Id != "" {
					convID = s.Conversation.Id
				}
				break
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
					h.Svc.RememberSessionConversation(sid, convID)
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
		d := messageProtoDigest(msg)
		if prev, ok := sentDigests[msg.Seq]; ok && prev == d {
			return
		}
		sentDigests[msg.Seq] = d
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
		for idx, m := range allMsgs {
			if m.Seq <= afterSeq || idx < tailCutoff {
				sentDigests[m.Seq] = messageProtoDigest(m)
				if m.Role == sidekickv1.Role_ROLE_ASSISTANT {
					lastAssistant = m
				}
			} else {
				emitMsg(m)
			}
		}
		if ls != nil && lastAssistant != nil && afterSeq > 0 {
			ls.onCommittedMessage(lastAssistant)
		}
	}

	// Resolve optional provider control path (e.g. Pi's SIDEKICK_PI_SESSION_FILE)
	// so native per-agent adapters can tail sideband token streams alongside transcripts.
	controlPath := h.resolveSessionControlPath(sid)

	streams := h.Streams
	if streams == nil {
		streams = agentstream.NewRegistry()
	}
	ch, err := streams.Watch(ctx, tool, agentstream.WatchRequest{
		Handle:      handle,
		Parser:      parser,
		StateDir:    h.Svc.StateDir,
		ControlPath: controlPath,
	})
	if err != nil {
		return
	}
	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-ch:
			if !ok {
				return
			}
			if ev.Reset {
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

func (h *RemoteHandler) streamRPCSession(ctx context.Context, peerID, sid string, rtSess runtime.Session, afterSeq uint64, notifyOnly bool) {
	// Notify-only subscribers are background listeners (phone asleep in a pocket):
	// they need lifecycle signals but must not pay for message bodies or the
	// ~25Hz streaming draft firehose. Asking for the impossible message seq keeps
	// the runtime replay backlog empty so even the initial burst stays small.
	effectiveAfterSeq := afterSeq
	if notifyOnly {
		effectiveAfterSeq = ^uint64(0)
	}
	ch := rtSess.Subscribe(ctx, effectiveAfterSeq)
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
				if h.Svc.Media != nil {
					if enriched := h.Svc.Media.EnrichMessages(rtSess.Cwd(), []*sidekickv1.Message{msg}); len(enriched) == 1 {
						msg = enriched[0]
					}
				}
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Message{Message: msg},
				})
			}
			if ev.Draft != nil {
				if !notifyOnly {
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
