package history

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestCleanUserPromptAndCodexSystemFilter(t *testing.T) {
	if got := CleanUserPrompt("<environment_context>\n<cwd>/home/r</cwd>\n</environment_context>"); got != "" {
		t.Fatalf("expected empty after stripping environment_context, got %q", got)
	}
	if got := CleanUserPrompt("<system-reminder>ignore</system-reminder>\nFix the login bug\n<ide_opened_file>foo.kt</ide_opened_file>"); got != "Fix the login bug" {
		t.Fatalf("CleanUserPrompt = %q, want %q", got, "Fix the login bug")
	}

	tmp := t.TempDir()
	path := filepath.Join(tmp, "rollout-20261126-clean-1.jsonl")
	lines := strings.Join([]string{
		`{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"clean-1","cwd":"/home/r/Scripts/demo"}}`,
		`{"timestamp":"2026-11-26T10:00:01Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"You are Codex..."}]}}`,
		`{"timestamp":"2026-11-26T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context><cwd>/home/r</cwd></environment_context>"}]}}`,
		`{"timestamp":"2026-11-26T10:00:03Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Real user question"}]}}`,
		`{"timestamp":"2026-11-26T10:00:04Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Clean answer."}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(lines), 0o600); err != nil {
		t.Fatal(err)
	}

	p := CodexParser{}
	entries, err := p.List(context.Background(), tmp)
	if err != nil || len(entries) != 1 {
		t.Fatalf("List got %d entries (err=%v)", len(entries), err)
	}
	if entries[0].Title != "Real user question" {
		t.Fatalf("Title = %q, want %q", entries[0].Title, "Real user question")
	}
	h, err := p.Find(context.Background(), tmp, "clean-1")
	if err != nil {
		t.Fatal(err)
	}
	msgs, _, err := p.Messages(context.Background(), h, 0, 0, 50)
	if err != nil {
		t.Fatal(err)
	}
	if len(msgs) != 2 || msgs[0].Role != sidekickv1.Role_ROLE_USER || msgs[1].Role != sidekickv1.Role_ROLE_ASSISTANT {
		t.Fatalf("expected only user+assistant messages, got %d: %+v", len(msgs), msgs)
	}
}

func TestFastCodexLargeFileSummaryAndFind(t *testing.T) {
	tmp := t.TempDir()
	path := filepath.Join(tmp, "rollout-large-999.jsonl")
	var sb strings.Builder
	sb.WriteString(`{"timestamp":"2026-11-26T10:00:00Z","type":"session_meta","payload":{"id":"large-999","cwd":"/home/r/Scripts/demo"}}` + "\n")
	sb.WriteString(`{"timestamp":"2026-11-26T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Big rollout title"}]}}` + "\n")
	pad := strings.Repeat("x", 4096)
	for i := 0; i < 80; i++ {
		sb.WriteString(`{"timestamp":"2026-11-26T10:00:02Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":"` + pad + `"}}` + "\n")
	}
	sb.WriteString(`{"timestamp":"2026-11-26T10:05:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Final tail preview"}]}}` + "\n")
	if err := os.WriteFile(path, []byte(sb.String()), 0o600); err != nil {
		t.Fatal(err)
	}

	p := CodexParser{}
	entries, err := p.List(context.Background(), tmp)
	if err != nil || len(entries) != 1 {
		t.Fatalf("List got %d entries (err=%v)", len(entries), err)
	}
	if entries[0].Title != "Big rollout title" || entries[0].Preview != "Final tail preview" {
		t.Fatalf("summary mismatch: title=%q preview=%q", entries[0].Title, entries[0].Preview)
	}
	h, err := p.Find(context.Background(), tmp, "large-999")
	if err != nil || h.Path != path {
		t.Fatalf("Find failed: h=%+v err=%v", h, err)
	}
}
