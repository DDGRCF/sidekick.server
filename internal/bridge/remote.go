package bridge

import (
	"context"
	"errors"
	"hash/fnv"
	"path/filepath"
	"sync"
	"sync/atomic"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/mux"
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
}

// RemoteHandler dispatches L3 protobuf Frames to Service and manages per-peer stream subscriptions.
type RemoteHandler struct {
	Svc   *Service
	Agent string
	Send  FrameSender

	mu            sync.Mutex
	subs          map[subKey]*subEntry
	lastRemoteIn  map[string]time.Time
	localTyping   map[string]time.Time
	nextEventID   atomic.Uint64
	screenIdleDur time.Duration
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
		subs:          make(map[subKey]*subEntry),
		lastRemoteIn:  make(map[string]time.Time),
		localTyping:   make(map[string]time.Time),
		screenIdleDur: idle,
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

// HandleFrame processes one incoming L3 Frame from peerID.
func (h *RemoteHandler) HandleFrame(ctx context.Context, peerID string, f *sidekickv1.Frame) {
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
		msgs, more, err := h.Svc.GetMessages(ctx, req.Tool, req.ConversationId, req.AfterSeq, req.Limit)
		if err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		reset := false
		if req.AfterSeq > 0 && len(msgs) == 0 {
			// Check if total history is now shorter than after_seq (compaction/rewrite).
			all, _, allErr := h.Svc.GetMessages(ctx, req.Tool, req.ConversationId, 0, 500)
			if allErr == nil && uint64(len(all)) < req.AfterSeq {
				reset = true
			}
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
		if err := h.Svc.Input(ctx, peerID, req.SessionId, req.Text, req.Submit); err != nil {
			h.replyErr(ctx, peerID, f.Id, err)
			return
		}
		h.replyAck(ctx, peerID, f.Id)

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
		sess, err := h.Svc.StartSession(ctx, peerID, req.Tool, req.Cwd, req.ResumeConversationId, "")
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
	}
}

func (h *RemoteHandler) markRemoteInput(sid string) {
	h.mu.Lock()
	h.lastRemoteIn[sid] = time.Now()
	h.mu.Unlock()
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
	sid := req.SessionId

	wantScreen := false
	wantMessages := false
	for _, st := range req.Streams {
		if st == sidekickv1.Stream_STREAM_SCREEN {
			wantScreen = true
		}
		if st == sidekickv1.Stream_STREAM_MESSAGES {
			wantMessages = true
		}
	}

	h.unsubscribe(peerID, sid)
	subCtx, cancel := context.WithCancel(ctx)
	h.mu.Lock()
	h.subs[subKey{peerID: peerID, sessionID: sid}] = &subEntry{cancel: cancel}
	h.mu.Unlock()

	h.Svc.auditAction(peerID, "subscribe", sid, 0, "", true, "")
	h.replyAck(ctx, peerID, replyTo)

	if wantScreen {
		go h.streamScreen(subCtx, peerID, sid)
	}
	if wantMessages {
		go h.streamMessages(subCtx, peerID, sid, req.AfterSeq)
	}
	go h.watchSessionMetadata(subCtx, peerID, sid)
}

func fnv64(b []byte) uint64 {
	hasher := fnv.New64a()
	_, _ = hasher.Write(b)
	return hasher.Sum64()
}

func (h *RemoteHandler) streamScreen(ctx context.Context, peerID, sid string) {
	var revision uint64
	var lastHash uint64
	havePrev := false

	emitOnce := func() bool {
		capRes, err := h.Svc.Capture(ctx, sid, h.Svc.Cfg.MuxDumpLines)
		if err != nil {
			if errors.Is(err, mux.ErrNotFound) {
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Closed{Closed: &sidekickv1.SessionClosed{Reason: "session closed"}},
				})
				return false
			}
			return true
		}
		sum := fnv64(capRes.ANSI)
		if havePrev && sum == lastHash {
			return true
		}
		if havePrev {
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
		return true
	}

	if !emitOnce() {
		return
	}
	ticker := time.NewTicker(h.screenIdleDur)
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

func (h *RemoteHandler) streamMessages(ctx context.Context, peerID, sid string, afterSeq uint64) {
	if h.Svc.History == nil {
		return
	}
	sessions, err := h.Svc.ListSessions(ctx)
	if err != nil {
		return
	}
	var tool, convID string
	for _, s := range sessions {
		if s.Id == sid {
			tool = s.Tool
			if s.Conversation != nil {
				convID = s.Conversation.Id
			}
			break
		}
	}
	if tool == "" || convID == "" || !h.Svc.History.SupportsStructured(tool) {
		return
	}

	handle, parser, err := h.Svc.History.Find(ctx, tool, convID)
	if err != nil {
		return
	}

	// Send initial delta after afterSeq.
	curSeq := afterSeq
	msgs, _, err := parser.Messages(ctx, handle, afterSeq, 500)
	if err == nil {
		if h.Svc.Media != nil {
			msgs = h.Svc.Media.EnrichMessages(handle.Cwd, msgs)
		}
		for _, m := range msgs {
			h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
				SessionId: sid,
				Kind:      &sidekickv1.SessionEvent_Message{Message: m},
			})
			if m.Seq > curSeq {
				curSeq = m.Seq
			}
		}
	}

	ch, err := parser.Watch(ctx, handle)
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
				curSeq = 0
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Reset_{Reset_: true},
				})
				continue
			}
			if ev.Message != nil && ev.Message.Seq > curSeq {
				curSeq = ev.Message.Seq
				msg := ev.Message
				if h.Svc.Media != nil {
					if enriched := h.Svc.Media.EnrichMessages(handle.Cwd, []*sidekickv1.Message{msg}); len(enriched) == 1 {
						msg = enriched[0]
					}
				}
				h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
					SessionId: sid,
					Kind:      &sidekickv1.SessionEvent_Message{Message: msg},
				})
			}
		}
	}
}

func (h *RemoteHandler) watchSessionMetadata(ctx context.Context, peerID, sid string) {
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return
	}
	defer func() {
		_ = watcher.Close()
	}()
	if h.Svc.StateDir != "" {
		_ = watcher.Add(h.Svc.StateDir)
	}

	targetFile := filepath.Clean(filepath.Join(h.Svc.StateDir, sid+".json"))
	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-watcher.Events:
			if !ok {
				return
			}
			if filepath.Clean(ev.Name) != targetFile {
				continue
			}
			sessions, err := h.Svc.ListSessions(ctx)
			if err != nil {
				continue
			}
			for _, s := range sessions {
				if s.Id == sid {
					h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
						SessionId: sid,
						Kind:      &sidekickv1.SessionEvent_Updated{Updated: s},
					})
					break
				}
			}
		}
	}
}
