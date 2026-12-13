package bridge

import (
	"context"
	"encoding/json"
	"net"
	"strings"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

// One read-only subscription per visible editor buffer. A disconnected reader
// must release even a completely idle subscription without waiting for a turn.
func (s *SocketServer) watchRPC(parent context.Context, conn net.Conn, req ControlRequest) {
	rt := s.svc.Runtime.Get(req.ID)
	if rt == nil || !rt.ProtoSession().GetLive() || (req.Conv != "" && req.Conv != rt.ProtoSession().GetConversation().GetId()) {
		writeResp(conn, ControlResponse{Error: "RPC session ended or changed"})
		return
	}
	ctx, cancel := context.WithCancel(parent)
	defer cancel()
	go func() { var b [1]byte; _, _ = conn.Read(b[:]); cancel() }()
	var events <-chan runtime.Event
	if window, ok := rt.(interface {
		SubscribeWindow(context.Context, uint64, uint32, bool) <-chan runtime.Event
	}); ok {
		events = window.SubscribeWindow(ctx, req.After, 40, false)
	} else {
		events = rt.Subscribe(ctx, req.After)
	}
	enc := json.NewEncoder(conn)
	send := func(v any) bool {
		_ = conn.SetWriteDeadline(time.Now().Add(10 * time.Second))
		return enc.Encode(v) == nil
	}
	if !send(ControlResponse{OK: true, Session: rt.ProtoSession()}) {
		return
	}
	for {
		select {
		case <-ctx.Done():
			return
		case ev, ok := <-events:
			if !ok || ev.Closed != nil {
				return
			}
			frame := map[string]any{"ok": true}
			switch {
			case ev.Reset:
				frame["reset"] = true
			case ev.Message != nil:
				m := ev.Message
				var parts []string
				for _, part := range m.GetParts() {
					switch {
					case part.GetText() != nil:
						parts = append(parts, part.GetText().GetText())
					case part.GetToolCall() != nil:
						parts = append(parts, "› "+part.GetToolCall().GetName())
					case part.GetSystemEvent() != nil:
						parts = append(parts, part.GetSystemEvent().GetTitle())
					case part.GetMedia() != nil:
						parts = append(parts, "[Attachment]")
					}
				}
				frame["seq"] = m.GetSeq()
				frame["role"] = strings.TrimPrefix(m.GetRole().String(), "ROLE_")
				frame["text"] = strings.Join(parts, "\n")
			case ev.Draft != nil:
				frame["draft"] = ev.Draft.GetActive()
				frame["text"] = ev.Draft.GetText()
				frame["status"] = ev.Draft.GetStatus()
			case ev.Request != nil:
				frame["request"] = ev.Request.GetTitle()
				frame["resolved"] = ev.Request.GetResolved()
			case ev.Updated != nil:
				frame["session"] = ev.Updated
			case ev.Config != nil:
				frame["running"] = ev.Config.GetIsRunning()
			default:
				continue
			}
			if !send(frame) {
				return
			}
		}
	}
}
