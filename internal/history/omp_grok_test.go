package history

import (
	"context"
	"net/url"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestOmpParserTitleAndMessages(t *testing.T) {
	root := t.TempDir()
	ws := "/home/r/Scripts/sidekick.nvim"
	sessFile := filepath.Join(root, "-Scripts-sidekick.nvim", "2026-12-06T03-52-13Z_omp-conv-1.jsonl")
	if err := os.MkdirAll(filepath.Dir(sessFile), 0o755); err != nil {
		t.Fatal(err)
	}
	content := stringsJoin(
		`{"type":"title","v":1,"title":"OMP Title Card","source":"auto"}`,
		`{"type":"session","version":3,"id":"omp-conv-1","timestamp":"2026-12-06T03:52:13.000Z","cwd":"`+ws+`"}`,
		`{"type":"message","id":"m1","parentId":"","timestamp":"2026-12-06T03:52:14.000Z","message":{"role":"user","content":[{"type":"text","text":"Check omp history"}]}}`,
		`{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-06T03:52:15.000Z","message":{"role":"assistant","model":"gpt-5.6-luna","content":[{"type":"thinking","thinking":"Inspecting"},{"type":"text","text":"All good."}]}}`,
	)
	if err := os.WriteFile(sessFile, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}

	p := OmpParser{}
	entries, err := p.List(context.Background(), root)
	if err != nil || len(entries) != 1 {
		t.Fatalf("OmpParser.List = (%+v, %v), want 1 entry", entries, err)
	}
	if entries[0].GetTitle() != "OMP Title Card" || entries[0].GetTool() != "omp" || entries[0].GetCwd() != ws {
		t.Fatalf("unexpected omp history entry: %+v", entries[0])
	}

	h, err := p.Find(context.Background(), root, "omp-conv-1")
	if err != nil {
		t.Fatalf("OmpParser.Find: %v", err)
	}
	msgs, _, err := p.Messages(context.Background(), h, 0, 0, 50)
	if err != nil || len(msgs) != 2 {
		t.Fatalf("OmpParser.Messages = (%d msgs, %v), want 2", len(msgs), err)
	}
	if msgs[1].GetModel() != "gpt-5.6-luna" || msgs[1].GetParts()[0].GetThinking().GetText() != "Inspecting" {
		t.Fatalf("unexpected assistant message: %+v", msgs[1])
	}
}

func TestGrokParserSummaryAndMessages(t *testing.T) {
	root := t.TempDir()
	ws := "/home/r/Scripts/sidekick.nvim"
	sid := "01a2497c-137c-7c50-aad4-7b187eedafc3"
	sessDir := filepath.Join(root, url.PathEscape(ws), sid)
	if err := os.MkdirAll(sessDir, 0o755); err != nil {
		t.Fatal(err)
	}

	summary := `{"info":{"id":"` + sid + `","cwd":"` + ws + `"},"session_summary":"Run bash command","generated_title":"Run Echo Check","created_at":"2026-12-06T03:53:17Z","updated_at":"2026-12-06T03:53:22Z","num_chat_messages":5}`
	if err := os.WriteFile(filepath.Join(sessDir, "summary.json"), []byte(summary), 0o644); err != nil {
		t.Fatal(err)
	}
	chat := stringsJoin(
		`{"type":"system","content":"System prompt"}`,
		`{"type":"user","content":[{"type":"text","text":"<user_info>\nOS: linux\n</user_info>"}]}`,
		`{"type":"user","synthetic_reason":"skills","content":[{"type":"text","text":"<system-reminder>skill</system-reminder>"}]}`,
		`{"type":"user","prompt_index":0,"content":[{"type":"text","text":"<user_query>\nrun echo hi\n</user_query>"}]}`,
		`{"type":"reasoning","id":"rs1","summary":[{"type":"summary_text","text":"Need to run bash."}]}`,
		`{"type":"assistant","content":"Running now.","model_id":"grok-4.7","tool_calls":[{"id":"tc1","name":"run_terminal_command","arguments":"{\"command\":\"echo hi\"}"}]}`,
		`{"type":"tool_result","tool_call_id":"tc1","content":"exit: 0\nhi\n"}`,
		`{"type":"assistant","content":"Output is hi.","model_id":"grok-4.7"}`,
	)
	if err := os.WriteFile(filepath.Join(sessDir, "chat_history.jsonl"), []byte(chat), 0o644); err != nil {
		t.Fatal(err)
	}

	p := GrokParser{}
	entries, err := p.List(context.Background(), root)
	if err != nil || len(entries) != 1 {
		t.Fatalf("GrokParser.List = (%+v, %v), want 1 entry", entries, err)
	}
	if entries[0].GetTitle() != "Run Echo Check" || entries[0].GetTool() != "grok" || entries[0].GetCwd() != ws {
		t.Fatalf("unexpected grok history entry: %+v", entries[0])
	}

	h, err := p.Find(context.Background(), root, sid)
	if err != nil {
		t.Fatalf("GrokParser.Find: %v", err)
	}
	msgs, _, err := p.Messages(context.Background(), h, 0, 0, 50)
	if err != nil || len(msgs) != 4 {
		t.Fatalf("GrokParser.Messages = (%d msgs, %v), want 4", len(msgs), err)
	}
	if msgs[0].GetRole() != sidekickv1.Role_ROLE_USER || msgs[0].GetParts()[0].GetText().GetText() != "run echo hi" {
		t.Fatalf("unexpected user message: %+v", msgs[0])
	}
	if msgs[1].GetRole() != sidekickv1.Role_ROLE_ASSISTANT || len(msgs[1].GetParts()) != 3 {
		t.Fatalf("expected thinking + text + tool_call on first assistant msg, got %+v", msgs[1])
	}
	if msgs[1].GetParts()[0].GetThinking().GetText() != "Need to run bash." {
		t.Fatalf("expected merged reasoning part, got %+v", msgs[1].GetParts()[0])
	}
	if msgs[2].GetRole() != sidekickv1.Role_ROLE_TOOL || msgs[2].GetParts()[0].GetToolResult().GetOutput() != "exit: 0\nhi\n" {
		t.Fatalf("unexpected tool result msg: %+v", msgs[2])
	}
	if msgs[3].GetRole() != sidekickv1.Role_ROLE_ASSISTANT || msgs[3].GetParts()[0].GetText().GetText() != "Output is hi." {
		t.Fatalf("unexpected final assistant msg: %+v", msgs[3])
	}
}

func stringsJoin(lines ...string) string {
	out := ""
	for _, l := range lines {
		out += l + "\n"
	}
	return out
}
