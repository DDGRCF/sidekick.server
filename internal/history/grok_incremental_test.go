package history

import (
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

func appendRaw(t *testing.T, path, data string) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY|os.O_CREATE, 0o644)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = f.Close() }()
	if _, err := f.WriteString(data); err != nil {
		t.Fatal(err)
	}
}

func loadGrok(t *testing.T, path string) []*sidekickv1.Message {
	t.Helper()
	msgs, err := loadGrokMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	return msgs
}

func TestGrokIncrementalEquivalence(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "chat_history.jsonl")
	if err := os.WriteFile(path, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	lines := []string{
		`{"type":"user","timestamp":"2026-11-23T12:00:01Z","content":"run ls"}` + "\n",
		`{"type":"reasoning","timestamp":"2026-11-23T12:00:02Z","summary":[{"type":"summary_text","text":"need shell"}]}` + "\n",
		`{"type":"assistant","model_id":"grok-test","timestamp":"2026-11-23T12:00:03Z","content":"running","tool_calls":[{"id":"tc1","name":"bash","arguments":{"cmd":"ls"}}]}` + "\n",
		`{"type":"tool_result","tool_call_id":"tc1","timestamp":"2026-11-23T12:00:04Z","content":"go.mod"}` + "\n",
		`{"type":"reasoning","timestamp":"2026-11-23T12:00:05Z","summary":[{"type":"summary_text","text":"orphan next"}]}` + "\n",
		`{"type":"user","timestamp":"2026-11-23T12:00:06Z","content":"thanks"}` + "\n",
		`{"type":"assistant","model_id":"grok-test","timestamp":"2026-11-23T12:00:07Z","content":"done"}` + "\n",
	}
	for _, ln := range lines {
		appendRaw(t, path, ln)
		_ = loadGrok(t, path) // exercise incremental append after every line
	}
	incr := loadGrok(t, path)
	cold, _, err := parseGrokChatHistory(path, 0)
	if err != nil {
		t.Fatal(err)
	}
	if len(incr) != len(cold) {
		t.Fatalf("count incr=%d cold=%d", len(incr), len(cold))
	}
	for i := range incr {
		if !proto.Equal(incr[i], cold[i]) {
			t.Fatalf("msg %d differs:\nincr=%v\ncold=%v", i, incr[i], cold[i])
		}
	}
}

func TestGrokIncrementalPendingAndPartial(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "chat_history.jsonl")
	appendRaw(t, path, `{"type":"user","timestamp":"2026-11-23T12:00:01Z","content":"hi"}`+"\n")
	base := loadGrok(t, path)
	if len(base) != 1 {
		t.Fatalf("base=%d", len(base))
	}
	// Reasoning-only tail: held pending, no new message.
	appendRaw(t, path, `{"type":"reasoning","timestamp":"2026-11-23T12:00:02Z","summary":[{"type":"summary_text","text":"thinking aloud"}]}`+"\n")
	if got := loadGrok(t, path); len(got) != 1 {
		t.Fatalf("pending reasoning leaked: %d msgs", len(got))
	}
	// Partial line without newline: not committed.
	appendRaw(t, path, `{"type":"assistant","model_id":"grok-test","timestamp":"2026-11-23T12:00:03Z","content":"ans`)
	if got := loadGrok(t, path); len(got) != 1 {
		t.Fatalf("partial line committed: %d msgs", len(got))
	}
	// Complete the line: thinking merges into the assistant message.
	appendRaw(t, path, `"}`+"\n")
	got := loadGrok(t, path)
	if len(got) != 2 {
		t.Fatalf("after completion: %d msgs", len(got))
	}
	parts := got[1].GetParts()
	if len(parts) == 0 || parts[0].GetThinking() == nil || parts[0].GetThinking().GetText() != "thinking aloud" {
		t.Fatalf("thinking not merged into assistant parts: %v", parts)
	}
	// Truncation: rewrite smaller, must fall back to cold-equivalent result.
	if err := os.WriteFile(path, []byte(`{"type":"user","timestamp":"2026-11-23T12:00:01Z","content":"hi"}`+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	afterTrunc := loadGrok(t, path)
	if len(afterTrunc) != 1 {
		t.Fatalf("after truncate: %d msgs", len(afterTrunc))
	}
}
