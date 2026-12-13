package bridge

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"net"
	"strings"
	"time"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"google.golang.org/protobuf/proto"
)

// Detect a rewritten transcript even when it still has the same length.
func messageAnchor(m *sidekickv1.Message) string {
	raw, _ := proto.MarshalOptions{Deterministic: true}.Marshal(m)
	sum := sha256.Sum256(raw)
	return fmt.Sprintf("%x", sum[:12])
}

func rpcAnchor(rt runtime.Session, req ControlRequest) *sidekickv1.Message {
	if req.After == 0 {
		return nil
	}
	ms := rt.Messages(req.After-1, 1)
	if len(ms) != 1 || ms[0].Seq != req.After || (req.Anchor != "" && messageAnchor(ms[0]) != req.Anchor) {
		return nil
	}
	return ms[0]
}

func toolOutput(r *sidekickv1.ToolResultPart, limit int) string {
	label := "Completed"
	if r.IsError {
		label = "Failed"
	}
	output := r.Output
	if len(output) > limit {
		for limit > 0 && !utf8.RuneStart(output[limit]) {
			limit--
		}
		output = output[:limit] + "…"
	}
	if r.Truncated {
		output += " [truncated]"
	}
	return label + " · " + output
}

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
	reset := req.After != 0 && rpcAnchor(rt, req) == nil
	if reset {
		req.After = 0
	}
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
	if !send(ControlResponse{OK: true, Session: rt.ProtoSession(), Reset: reset}) {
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
						call := part.GetToolCall()
						parts = append(parts, "› "+call.Name+" · "+strings.ToLower(strings.TrimPrefix(call.Status.String(), "TOOL_CALL_STATUS_")))
					case part.GetToolResult() != nil:
						frame["result"] = true
						parts = append(parts, toolOutput(part.GetToolResult(), 320))
					case part.GetSystemEvent() != nil:
						parts = append(parts, part.GetSystemEvent().GetTitle())
					case part.GetMedia() != nil:
						parts = append(parts, "[Attachment]")
					}
				}
				frame["seq"] = m.GetSeq()
				frame["anchor"] = messageAnchor(m)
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
