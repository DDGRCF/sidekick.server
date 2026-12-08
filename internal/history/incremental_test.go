package history

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

func TestPiIncrementalAppendPartialAndTruncate(t *testing.T) {
	path := filepath.Join(t.TempDir(), "pi.jsonl")
	initial := strings.Join([]string{
		`{"type":"session","id":"p1","cwd":"/repo"}`,
		`{"type":"message","id":"u1","parentId":"","timestamp":"2026-12-01T15:00:00Z","message":{"role":"user","content":"hello"}}`,
		`{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-01T15:00:01Z","message":{"role":"assistant","model":"m","content":[{"type":"toolCall","id":"tc1","name":"bash","arguments":{}}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}
	first, _, err := loadTreeJSONLMessagesCached("pi-test", path)
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 2 || first[1].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("unexpected initial messages: %v", first)
	}

	result := `{"type":"message","id":"r1","parentId":"a1","timestamp":"2026-12-01T15:00:02Z","message":{"role":"toolResult","toolCallId":"tc1","content":[{"type":"text","text":"ok"}]}}` + "\n"
	cut := len(result) / 2
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.WriteString(result[:cut]); err != nil {
		t.Fatal(err)
	}
	_ = f.Close()
	partial, _, err := loadTreeJSONLMessagesCached("pi-test", path)
	if err != nil {
		t.Fatal(err)
	}
	if len(partial) != 2 {
		t.Fatalf("partial line produced %d messages, want 2", len(partial))
	}

	f, err = os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(result[cut:])
	_ = f.Close()
	appended, _, err := loadTreeJSONLMessagesCached("pi-test", path)
	if err != nil {
		t.Fatal(err)
	}
	full, err := parsePiFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(appended) != len(full.msgs) {
		t.Fatalf("append count = %d, full = %d", len(appended), len(full.msgs))
	}
	for i := range full.msgs {
		if !proto.Equal(appended[i], full.msgs[i]) {
			t.Fatalf("append message %d differs", i)
		}
	}
	if first[1].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatal("previously returned snapshot was mutated")
	}

	rewritten := `{"type":"session","id":"p2","cwd":"/other"}` + "\n" +
		`{"type":"message","id":"u2","parentId":"","timestamp":"2026-12-01T16:00:00Z","message":{"role":"user","content":"new"}}` + "\n"
	if err := os.WriteFile(path, []byte(rewritten), 0o600); err != nil {
		t.Fatal(err)
	}
	truncated, _, err := loadTreeJSONLMessagesCached("pi-test", path)
	if err != nil {
		t.Fatal(err)
	}
	if len(truncated) != 1 || truncated[0].Id != "u2" {
		t.Fatalf("truncate did not rebuild: %v", truncated)
	}
}

func TestCodexIncrementalAppendMatchesFull(t *testing.T) {
	path := filepath.Join(t.TempDir(), "codex.jsonl")
	initial := strings.Join([]string{
		`{"timestamp":"2026-12-01T15:00:00Z","type":"session_meta","payload":{"id":"c1","cwd":"/repo"}}`,
		`{"timestamp":"2026-12-01T15:00:01Z","type":"response_item","payload":{"type":"function_call","name":"read_file","arguments":"{\"path\":\"a\"}","call_id":"call-1","status":"completed"}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}
	first, err := loadCodexMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 1 || first[0].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("unexpected initial messages: %v", first)
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"timestamp":"2026-12-01T15:00:02Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call-1","output":"ok"}}` + "\n")
	_ = f.Close()
	appended, err := loadCodexMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	full, err := parseCodexFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(appended) != len(full.msgs) {
		t.Fatalf("append count = %d, full = %d", len(appended), len(full.msgs))
	}
	for i := range full.msgs {
		if !proto.Equal(appended[i], full.msgs[i]) {
			t.Fatalf("append message %d differs", i)
		}
	}
	if first[0].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatal("previously returned snapshot was mutated")
	}
}

func TestClaudeIncrementalAppendMatchesFull(t *testing.T) {
	path := filepath.Join(t.TempDir(), "claude.jsonl")
	initial := strings.Join([]string{
		`{"type":"user","uuid":"u1","sessionId":"c1","timestamp":"2026-12-01T15:00:00Z","message":{"role":"user","content":"hello"}}`,
		`{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-12-01T15:00:01Z","message":{"role":"assistant","model":"m","content":[{"type":"tool_use","id":"tc1","name":"bash","input":{"command":"ls"}}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}
	first, err := loadClaudeMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 2 || first[1].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("unexpected initial messages: %v", first)
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"type":"user","uuid":"r1","parentUuid":"a1","timestamp":"2026-12-01T15:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tc1","content":"ok"}]}}` + "\n")
	_ = f.Close()
	appended, err := loadClaudeMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	full, err := parseClaudeFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(appended) != len(full.msgs) {
		t.Fatalf("append count = %d, full = %d", len(appended), len(full.msgs))
	}
	for i := range full.msgs {
		if !proto.Equal(appended[i], full.msgs[i]) {
			t.Fatalf("append message %d differs", i)
		}
	}
	if first[1].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatal("previously returned snapshot was mutated")
	}
}

func TestAntigravityIncrementalAppendAndStepReplacement(t *testing.T) {
	path := filepath.Join(t.TempDir(), "agy.jsonl")
	initial := strings.Join([]string{
		`{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-01T15:00:00Z","content":"<USER_REQUEST>hello</USER_REQUEST>"}`,
		`{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-01T15:00:01Z","content":"working","tool_calls":[{"name":"bash","args":{"command":"ls"}}]}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}
	first, err := loadAntigravityMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 2 {
		t.Fatalf("initial count = %d", len(first))
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-01T15:00:02Z","content":"ok"}` + "\n")
	_, _ = f.WriteString(`{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-01T15:00:01Z","content":"updated","tool_calls":[{"name":"bash","args":{"command":"ls"}}]}` + "\n")
	_ = f.Close()
	appended, err := loadAntigravityMessagesCached(path)
	if err != nil {
		t.Fatal(err)
	}
	full, _, _, _, err := parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(appended) != len(full) {
		t.Fatalf("append count = %d, full = %d", len(appended), len(full))
	}
	for i := range full {
		if !proto.Equal(appended[i], full[i]) {
			t.Fatalf("append message %d differs", i)
		}
	}
	if first[1].Parts[0].GetText().GetText() != "working" {
		t.Fatal("previously returned snapshot was mutated")
	}
}

func TestPiIncrementalBranchRebuildsMainChain(t *testing.T) {
	path := filepath.Join(t.TempDir(), "pi-branch.jsonl")
	initial := strings.Join([]string{
		`{"type":"session","id":"p1","cwd":"/repo"}`,
		`{"type":"message","id":"u1","parentId":"","message":{"role":"user","content":"hello"}}`,
		`{"type":"message","id":"a1","parentId":"u1","message":{"role":"assistant","content":"first branch"}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, _, err := loadTreeJSONLMessagesCached("pi-branch-test", path); err != nil {
		t.Fatal(err)
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"type":"message","id":"b1","parentId":"u1","message":{"role":"assistant","content":"second branch"}}` + "\n")
	_ = f.Close()
	got, _, err := loadTreeJSONLMessagesCached("pi-branch-test", path)
	if err != nil {
		t.Fatal(err)
	}
	want, err := parsePiFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != len(want.msgs) {
		t.Fatalf("branch count = %d, full = %d", len(got), len(want.msgs))
	}
	for i := range want.msgs {
		if !proto.Equal(got[i], want.msgs[i]) {
			t.Fatalf("branch message %d differs", i)
		}
	}
	if got[len(got)-1].Id != "b1" {
		t.Fatalf("active leaf = %s, want b1", got[len(got)-1].Id)
	}
}

func TestIncrementalCacheHandlesInodeReplacement(t *testing.T) {
	path := filepath.Join(t.TempDir(), "pi.jsonl")
	if err := os.WriteFile(path, []byte(`{"type":"session","id":"old","cwd":"/old"}`+"\n"+`{"type":"message","id":"u1","parentId":"","message":{"role":"user","content":"old"}}`+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	first, _, err := loadTreeJSONLMessagesCached("pi-inode-test", path)
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 1 || first[0].Id != "u1" {
		t.Fatalf("unexpected initial messages: %v", first)
	}
	replacement := filepath.Join(t.TempDir(), "replacement.jsonl")
	if err := os.WriteFile(replacement, []byte(`{"type":"session","id":"new","cwd":"/new"}`+"\n"+`{"type":"message","id":"u2","parentId":"","message":{"role":"user","content":"new"}}`+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(replacement, path); err != nil {
		t.Fatal(err)
	}
	got, _, err := loadTreeJSONLMessagesCached("pi-inode-test", path)
	if err != nil {
		t.Fatal(err)
	}
	if len(got) != 1 || got[0].Id != "u2" {
		t.Fatalf("inode replacement did not rebuild: %v", got)
	}
}

func TestReadIncrementalLinesCommitsOnlyCompleteLines(t *testing.T) {
	path := filepath.Join(t.TempDir(), "lines.jsonl")
	if err := os.WriteFile(path, []byte("one\npar"), 0o600); err != nil {
		t.Fatal(err)
	}
	var got []string
	offset, err := readIncrementalLines(path, 0, func(line []byte) error {
		got = append(got, string(line))
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if offset != 4 || strings.Join(got, ",") != "one" {
		t.Fatalf("offset=%d lines=%v", offset, got)
	}
	f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString("tial\nthree\n")
	_ = f.Close()
	offset, err = readIncrementalLines(path, offset, func(line []byte) error {
		got = append(got, string(line))
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if offset != 18 || strings.Join(got, ",") != "one,partial,three" {
		t.Fatalf("offset=%d lines=%v", offset, got)
	}
}
