package runtime

import (
	"context"
	"fmt"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func newTestBase(t *testing.T) *sessionBase {
	t.Helper()
	return newSessionBase(StartSpec{
		SID:  "pi ordering",
		Tool: "pi",
		Cwd:  t.TempDir(),
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED)
}

func textPart(s string) *sidekickv1.Part {
	return &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: s}}}
}

// A message appended while the backlog was still draining used to overtake it,
// because the backlog was sent from a second goroutine while live events were
// written to the same channel directly.
func TestSubscribeBacklogPrecedesLiveEvents(t *testing.T) {
	b := newTestBase(t)
	b.appendMessage(sidekickv1.Role_ROLE_USER, "", "", textPart("one"))
	b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", textPart("two"))

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	ch := b.SubscribeWindow(ctx, 0, 0, false)

	// Append immediately: the backlog may not have left the writer yet.
	b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", textPart("three"))

	var seqs []uint64
	deadline := time.After(2 * time.Second)
	for len(seqs) < 3 {
		select {
		case ev, ok := <-ch:
			if !ok {
				t.Fatalf("channel closed early, got seqs %v", seqs)
			}
			if ev.Message != nil {
				seqs = append(seqs, ev.Message.Seq)
			}
		case <-deadline:
			t.Fatalf("timed out, got seqs %v", seqs)
		}
	}
	for i, seq := range seqs {
		if seq != uint64(i+1) {
			t.Fatalf("out-of-order delivery: %v", seqs)
		}
	}
}

// The 40ms draft coalescing timer must never let a stale draft arrive after the
// message that commits it.
func TestPendingDraftIsFlushedBeforeCommit(t *testing.T) {
	b := newTestBase(t)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	ch := b.SubscribeWindow(ctx, 0, 0, false)

	// First draft flips active -> emitted immediately.
	b.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: true, Text: "a"})
	// Second draft only marks the state dirty; the flush timer has not fired yet.
	b.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: true, Text: "ab"})
	// Commit inside that window.
	b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", textPart("ab"))

	var order []string
	deadline := time.After(2 * time.Second)
	for len(order) < 3 {
		select {
		case ev, ok := <-ch:
			if !ok {
				t.Fatalf("channel closed early, got %v", order)
			}
			switch {
			case ev.Message != nil:
				order = append(order, "message")
			case ev.Draft != nil:
				order = append(order, "draft:"+ev.Draft.GetText())
			}
		case <-deadline:
			t.Fatalf("timed out, got %v", order)
		}
	}
	if order[0] != "draft:a" || order[1] != "draft:ab" || order[2] != "message" {
		t.Fatalf("expected draft(a), draft(ab), message; got %v", order)
	}
}

// Closing must deliver the Closed event and everything queued before it.
func TestCloseFlushesQueuedEvents(t *testing.T) {
	b := newTestBase(t)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	ch := b.SubscribeWindow(ctx, 0, 0, false)

	b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", textPart("tail"))
	b.markClosed("done")

	sawMessage := false
	sawClosed := false
	deadline := time.After(2 * time.Second)
	for !sawClosed {
		select {
		case ev, ok := <-ch:
			if !ok {
				if !sawClosed {
					t.Fatal("channel closed without a Closed event")
				}
				return
			}
			if ev.Message != nil {
				sawMessage = true
			}
			if ev.Closed != nil {
				if !sawMessage {
					t.Fatal("Closed arrived before the queued message")
				}
				sawClosed = true
			}
		case <-deadline:
			t.Fatalf("timed out (message=%v closed=%v)", sawMessage, sawClosed)
		}
	}
}

// A provider that reuses a call id in a new turn must not rewrite the message
// the stale seq points at; the update becomes a new message instead.
func TestReusedCallIDDoesNotOverwriteHistory(t *testing.T) {
	b := newTestBase(t)

	first := b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "call_1-call", "", textPart("old turn"))
	if first == nil || first.Seq != 1 {
		t.Fatalf("unexpected first message: %+v", first)
	}

	got := b.updateMessage(1, sidekickv1.Role_ROLE_ASSISTANT, "call_1-call", "", textPart("same id, same turn"))
	if got == nil || got.Seq != 1 {
		t.Fatalf("matching id must update in place, got %+v", got)
	}

	// Same seq, different id: a stale map entry pointing at another message.
	stale := b.updateMessage(1, sidekickv1.Role_ROLE_ASSISTANT, "call_2-call", "", textPart("new turn"))
	if stale == nil || stale.Seq != 2 {
		t.Fatalf("conflicting id must append, got %+v", stale)
	}
	if b.messages[0].Parts[0].GetText().GetText() != "same id, same turn" {
		t.Fatalf("history was rewritten: %q", b.messages[0].Parts[0].GetText().GetText())
	}
}

func TestDeadProcSendPromptDoesNotAppendUserMessage(t *testing.T) {
	done := make(chan struct{})
	close(done)
	deadProc := &stdioProc{done: done}
	if deadProc.alive() {
		t.Fatal("expected exited stdioProc to report alive=false")
	}

	b := newTestBase(t)
	claude := &claudeRPCSession{sessionBase: b, proc: deadProc}
	if err := claude.SendPrompt(t.Context(), "hello after crash"); err == nil {
		t.Fatal("expected SendPrompt on dead claude proc to fail")
	}
	if len(b.messages) != 0 {
		t.Fatalf("expected 0 appended messages on dead proc, got %d", len(b.messages))
	}

	codex := &codexRPCSession{sessionBase: newTestBase(t), proc: deadProc}
	if err := codex.SendPrompt(t.Context(), "hello after crash"); err == nil {
		t.Fatal("expected SendPrompt on dead codex proc to fail")
	}
	if len(codex.messages) != 0 {
		t.Fatalf("expected 0 appended messages on dead codex proc, got %d", len(codex.messages))
	}

	acp := &acpRPCSession{sessionBase: newTestBase(t), proc: deadProc}
	if err := acp.SendPrompt(t.Context(), "hello after crash"); err == nil {
		t.Fatal("expected SendPrompt on dead acp proc to fail")
	}
	if len(acp.messages) != 0 {
		t.Fatalf("expected 0 appended messages on dead acp proc, got %d", len(acp.messages))
	}

	pi := &piRPCSession{sessionBase: newTestBase(t), proc: deadProc}
	if err := pi.SendPrompt(t.Context(), "hello after crash"); err == nil {
		t.Fatal("expected SendPrompt on dead pi proc to fail")
	}
	if len(pi.messages) != 0 {
		t.Fatalf("expected 0 appended messages on dead pi proc, got %d", len(pi.messages))
	}
}

func TestACPProgressOrder(t *testing.T) {
	for _, agent := range []string{"opencode", "devin", "grok", "antigravity"} {
		for _, mode := range []string{"live", "replay"} {
			for _, ids := range []string{"anonymous", "shared", "distinct"} {
				t.Run(agent+"/"+mode+"/"+ids, func(t *testing.T) {
					s := &acpRPCSession{
						sessionBase: newSessionBase(StartSpec{Tool: agent, SID: "ordering", Cwd: t.TempDir()}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED),
						toolCallSeq: map[string]uint64{}, toolResultSeq: map[string]uint64{},
						toolMeta: map[string]acpToolMeta{}, toolLastEmit: map[string]time.Time{},
					}
					if mode == "replay" {
						s.beginReplayCapture(true)
						defer s.endReplayCapture()
					} else {
						s.setRunning(true)
					}
					emit := func(f string, args ...any) { s.handleSessionUpdate([]byte(fmt.Sprintf(`{"update":{`+f+`}}`, args...))) }
					text := func(id, chunk string) {
						switch ids {
						case "anonymous":
							id = ""
						case "shared":
							id = "same"
						}
						emit(`"sessionUpdate":"agent_message_chunk","messageId":%q,"content":{"type":"text","text":%q}`, id, chunk)
					}
					text("1", "收到")
					text("1", "两个问题。")
					emit(`"sessionUpdate":"tool_call","toolCallId":"read","title":"read"`)
					if mode == "live" {
						s.mu.Lock()
						active := s.draft.GetActive() && s.draft.GetText() == "" && s.cfg.GetIsRunning()
						s.mu.Unlock()
						if !active {
							t.Fatal("a tool should clear the committed draft without ending the turn")
						}
					}
					emit(`"sessionUpdate":"tool_call_update","toolCallId":"read","status":"completed","rawOutput":"ok"`)
					text("2", "定位到")
					text("2", "了。")
					emit(`"sessionUpdate":"tool_call_update","toolCallId":"edit","status":"in_progress","title":"edit","rawInput":{"filePath":"main.kt"}`)
					text("3", "已")
					emit(`"sessionUpdate":"tool_call_update","toolCallId":"edit","status":"completed","title":"main.kt","rawInput":{}`)
					text("3", "完成。")
					if mode == "live" {
						s.finalizePromptTurn()
					}
					msgs := s.Messages(0, 0)
					if len(msgs) != 6 {
						t.Fatalf("got %d messages: %v", len(msgs), msgs)
					}
					for i, want := range map[int]string{0: "收到两个问题。", 3: "定位到了。", 5: "已完成。"} {
						if got := msgs[i].Parts[0].GetText().GetText(); got != want {
							t.Errorf("message %d: got %q, want %q", i, got, want)
						}
					}
					if call := msgs[4].Parts[0].GetToolCall(); agent == "opencode" && (call.GetName() != "edit" || call.GetInputJson() != `{"filePath":"main.kt"}`) {
						t.Fatalf("lost action or target on completion: %v", call)
					}
					if msgs[1].Parts[0].GetToolCall().GetCallId() != "read" || msgs[2].Parts[0].GetToolResult().GetCallId() != "read" || msgs[4].Parts[0].GetToolCall().GetCallId() != "edit" {
						t.Fatal(msgs)
					}
				})
			}
		}
	}
}

func TestStructuredAgentProgressOrder(t *testing.T) {
	for _, agent := range []string{"claude", "pi", "omp", "codex"} {
		t.Run(agent, func(t *testing.T) {
			b := newSessionBase(StartSpec{Tool: agent, SID: "test", Cwd: t.TempDir()}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED)
			switch agent {
			case "claude":
				s := &claudeRPCSession{sessionBase: b, toolCallSeq: map[string]uint64{}, blockToolID: map[int]string{}, toolMeta: map[string]*claudeToolMeta{}}
				s.handleStreamEvent([]byte(`{"type":"content_block_delta","delta":{"type":"text_delta","text":"before"}}`))
				s.handleStreamEvent([]byte(`{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"read","name":"Read"}}`))
				s.handleStreamEvent([]byte(`{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}`))
				s.handleLine([]byte(`{"type":"assistant","uuid":"a","message":{"role":"assistant","content":[{"type":"text","text":"before"},{"type":"tool_use","id":"read","name":"Read","input":{}},{"type":"text","text":"after"}]}}`))
			case "pi", "omp":
				s := &piRPCSession{sessionBase: b, toolCallSeq: map[string]uint64{}, toolMeta: map[string]piToolMeta{}}
				s.handleMessageUpdate([]byte(`{"type":"text_delta","delta":"before"}`))
				s.handleMessageUpdate([]byte(`{"type":"toolcall_start","id":"read","toolName":"Read"}`))
				s.handleMessageUpdate([]byte(`{"type":"toolcall_end","toolCall":{"id":"read","name":"Read","arguments":{}}}`))
				s.handleMessageEnd([]byte(`{"message":{"id":"a","role":"assistant","content":[{"type":"text","text":"before"},{"type":"toolCall","id":"read","name":"Read","arguments":{}},{"type":"text","text":"after"}]}}`))
			case "codex":
				s := &codexRPCSession{sessionBase: b, itemCallSeq: map[string]uint64{}, itemMeta: map[string]codexToolMeta{}}
				s.handleNotification("item/agentMessage/delta", []byte(`{"delta":"before"}`))
				s.handleNotification("item/completed", []byte(`{"item":{"type":"agentMessage","id":"a","text":"before"}}`))
				s.handleNotification("item/started", []byte(`{"item":{"type":"commandExecution","id":"read","command":"ls"}}`))
				s.handleNotification("item/completed", []byte(`{"item":{"type":"agentMessage","id":"b","text":"after"}}`))
			}
			msgs := b.Messages(0, 0)
			if len(msgs) != 3 || msgs[0].Parts[0].GetText().GetText() != "before" || msgs[1].Parts[0].GetToolCall().GetCallId() != "read" || msgs[2].Parts[0].GetText().GetText() != "after" {
				t.Fatalf("expected text/tool/text, got %v", msgs)
			}
		})
	}
}
