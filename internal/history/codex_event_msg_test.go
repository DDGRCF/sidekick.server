package history

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestParseCodexEventMsgKeepsCommentary(t *testing.T) {
	// event_msg/agent_message carries the assistant's between-step narration; without it the phone
	// only shows tool rows and the conversation reads like a command log.
	got := parseCodexEventMsg(
		json.RawMessage(`{"type":"agent_message","message":"I'm checking the environment first.","phase":"commentary"}`),
		1700000000000, "gpt-5",
	)
	if got == nil || got.Role != sidekickv1.Role_ROLE_ASSISTANT || len(got.Parts) != 1 {
		t.Fatalf("commentary dropped: %+v", got)
	}
	if txt := got.Parts[0].GetText().GetText(); txt != "I'm checking the environment first." {
		t.Fatalf("text = %q", txt)
	}

	// Everything else on the event_msg channel (token counts, task lifecycle) must stay out of the
	// transcript, and a blank message is not a message.
	for _, raw := range []string{
		`{"type":"token_count"}`,
		`{"type":"task_started"}`,
		`{"type":"agent_message","message":"   "}`,
	} {
		if msg := parseCodexEventMsg(json.RawMessage(raw), 0, ""); msg != nil {
			t.Fatalf("%s produced %+v", raw, msg)
		}
	}
}

func TestParseCodexFileEventMsgDedup(t *testing.T) {
	lines := []string{
		`{"timestamp":"2026-07-04T08:00:00Z","type":"session_meta","payload":{"id":"codex-dedup-1","cwd":"/home/r/Scripts/demo"}}`,
		`{"timestamp":"2026-07-04T08:00:01Z","type":"turn_context","payload":{"model":"gpt-5"}}`,
		`{"timestamp":"2026-07-04T08:00:02Z","type":"response_item","payload":{"type":"message","id":"u1","role":"user","content":[{"type":"input_text","text":"Check repo"}]}}`,
		// 1. Legacy event_msg-only commentary (no following response_item).
		`{"timestamp":"2026-07-04T08:00:03Z","type":"event_msg","payload":{"type":"agent_message","message":"Legacy commentary only.","phase":"commentary"}}`,
		// 2. event_msg -> token_count -> response_item with identical commentary text: keep 1, preserve response_item Id.
		`{"timestamp":"2026-07-04T08:00:04Z","type":"event_msg","payload":{"type":"agent_message","message":"Dual commentary.","phase":"commentary"}}`,
		`{"timestamp":"2026-07-04T08:00:04Z","type":"event_msg","payload":{"type":"token_count"}}`,
		`{"timestamp":"2026-07-04T08:00:04Z","type":"response_item","payload":{"type":"message","id":"msg_c1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Dual commentary."}]}}`,
		// 3. response_item -> event_msg with identical text: keep 1.
		`{"timestamp":"2026-07-04T08:00:05Z","type":"response_item","payload":{"type":"message","id":"msg_r1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Reverse order dual."}]}}`,
		`{"timestamp":"2026-07-04T08:00:05Z","type":"event_msg","payload":{"type":"agent_message","message":"Reverse order dual.","phase":"commentary"}}`,
		// 4. Distinct consecutive assistant messages: keep both.
		`{"timestamp":"2026-07-04T08:00:06Z","type":"event_msg","payload":{"type":"agent_message","message":"First distinct step.","phase":"commentary"}}`,
		`{"timestamp":"2026-07-04T08:00:07Z","type":"event_msg","payload":{"type":"agent_message","message":"Second distinct step.","phase":"commentary"}}`,
		// 5. Modern response_item-only commentary.
		`{"timestamp":"2026-07-04T08:00:08Z","type":"response_item","payload":{"type":"message","id":"msg_m1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Modern commentary only."}]}}`,
		// 6. event_msg -> response_item dual final_answer: keep 1, preserve response_item Id.
		`{"timestamp":"2026-07-04T08:00:09Z","type":"event_msg","payload":{"type":"agent_message","message":"All done.","phase":"final_answer"}}`,
		`{"timestamp":"2026-07-04T08:00:09Z","type":"response_item","payload":{"type":"message","id":"msg_f1","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"All done."}]}}`,
	}

	path := filepath.Join(t.TempDir(), "rollout-dedup.jsonl")
	content := ""
	for _, l := range lines {
		content += l + "\n"
	}
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}

	parsed, err := parseCodexFile(path)
	if err != nil {
		t.Fatal(err)
	}

	want := []struct {
		role sidekickv1.Role
		id   string
		text string
	}{
		{sidekickv1.Role_ROLE_USER, "u1", "Check repo"},
		{sidekickv1.Role_ROLE_ASSISTANT, "", "Legacy commentary only."},
		{sidekickv1.Role_ROLE_ASSISTANT, "msg_c1", "Dual commentary."},
		{sidekickv1.Role_ROLE_ASSISTANT, "msg_r1", "Reverse order dual."},
		{sidekickv1.Role_ROLE_ASSISTANT, "", "First distinct step."},
		{sidekickv1.Role_ROLE_ASSISTANT, "", "Second distinct step."},
		{sidekickv1.Role_ROLE_ASSISTANT, "msg_m1", "Modern commentary only."},
		{sidekickv1.Role_ROLE_ASSISTANT, "msg_f1", "All done."},
	}
	if len(parsed.msgs) != len(want) {
		t.Fatalf("got %d messages, want %d", len(parsed.msgs), len(want))
	}
	for i, w := range want {
		m := parsed.msgs[i]
		if m.Seq != uint64(i+1) {
			t.Fatalf("msg[%d].Seq = %d, want %d", i, m.Seq, i+1)
		}
		if m.Role != w.role || m.Id != w.id {
			t.Fatalf("msg[%d] = (role=%v, id=%q), want (%v, %q)", i, m.Role, m.Id, w.role, w.id)
		}
		if got := m.Parts[0].GetText().GetText(); got != w.text {
			t.Fatalf("msg[%d].Text = %q, want %q", i, got, w.text)
		}
	}
}
