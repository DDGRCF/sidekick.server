package history

import (
	"context"
	"database/sql"
	"path/filepath"
	"testing"

	_ "modernc.org/sqlite"
)

func createTestOpencodeDB(t *testing.T, dbPath string) {
	t.Helper()
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()
	mustExec := func(q string, args ...any) {
		t.Helper()
		if _, err := db.Exec(q, args...); err != nil {
			t.Fatalf("%s: %v", q, err)
		}
	}
	mustExec(`CREATE TABLE session (
		id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, parent_id TEXT, title TEXT,
		time_created INTEGER, time_updated INTEGER, time_archived INTEGER, model TEXT, agent TEXT)`)
	mustExec(`CREATE TABLE message (
		id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT)`)
	mustExec(`CREATE TABLE part (
		id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT)`)

	mustExec(`INSERT INTO session VALUES ('ses_real', 'p', '/tmp/proj', NULL, 'Real conversation', 1000, 9000, NULL, '{}', 'build')`)
	mustExec(`INSERT INTO session VALUES ('ses_btw', 'p', '/tmp/proj', NULL, 'sidekick btw', 2000, 9500, NULL, '{}', 'build')`)
	mustExec(`INSERT INTO session VALUES ('ses_child', 'p', '/tmp/proj', 'ses_real', 'Subagent', 1000, 9100, NULL, '{}', 'build')`)
	mustExec(`INSERT INTO session VALUES ('ses_old', 'p', '/tmp/other', NULL, 'Archived', 500, 600, 700, '{}', 'build')`)

	mustExec(`INSERT INTO message VALUES ('msg_u1', 'ses_real', 1001, 1001, '{"role":"user","time":{"created":1001}}')`)
	mustExec(`INSERT INTO message VALUES ('msg_a1', 'ses_real', 1002, 1003,
		'{"role":"assistant","model":{"providerID":"opencode","modelID":"free"},"time":{"created":1002}}')`)
	mustExec(`INSERT INTO part VALUES ('prt_1', 'msg_u1', 'ses_real', 1001, 1001, '{"type":"text","text":"list files"}')`)
	mustExec(`INSERT INTO part VALUES ('prt_2', 'msg_a1', 'ses_real', 1002, 1002, '{"type":"step-start"}')`)
	mustExec(`INSERT INTO part VALUES ('prt_3', 'msg_a1', 'ses_real', 1002, 1002, '{"type":"reasoning","text":"need shell"}')`)
	mustExec(`INSERT INTO part VALUES ('prt_4', 'msg_a1', 'ses_real', 1002, 1002,
		'{"type":"tool","tool":"bash","callID":"call-1","state":{"status":"completed","input":{"command":"ls"},"output":"a.txt"}}')`)
	mustExec(`INSERT INTO part VALUES ('prt_5', 'msg_a1', 'ses_real', 1003, 1003, '{"type":"text","text":"done"}')`)
}

func TestOpenCodeListFromDatabase(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "opencode.db")
	createTestOpencodeDB(t, dbPath)
	root := OpenCodeParser{}.Roots(ToolCfg{Root: dbPath})
	if len(root) != 1 || root[0] != dbPath {
		t.Fatalf("roots = %v", root)
	}
	entries, err := OpenCodeParser{}.List(context.Background(), dbPath)
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 {
		t.Fatalf("entries = %d, want only the live root session: %+v", len(entries), entries)
	}
	e := entries[0]
	if e.GetConversation().GetId() != "ses_real" || e.GetCwd() != "/tmp/proj" ||
		e.GetTitle() != "Real conversation" || e.GetUpdatedUnixMs() != 9000 {
		t.Fatalf("unexpected entry: %+v", e)
	}
}

func TestOpenCodeFindAndMessages(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "opencode.db")
	createTestOpencodeDB(t, dbPath)
	ctx := context.Background()

	h, err := OpenCodeParser{}.Find(ctx, dbPath, "ses_real")
	if err != nil {
		t.Fatal(err)
	}
	if h.Cwd != "/tmp/proj" || !h.Resumable || h.Path != dbPath {
		t.Fatalf("unexpected handle: %+v", h)
	}
	if _, err := (OpenCodeParser{}).Find(ctx, dbPath, "ses_btw"); err == nil {
		t.Fatal("btw session must not resolve")
	}
	if _, err := (OpenCodeParser{}).Find(ctx, dbPath, "bogus"); err == nil {
		t.Fatal("ids without the ses_ prefix must be rejected")
	}

	msgs, more, err := OpenCodeParser{}.Messages(ctx, h, 0, 0, 50)
	if err != nil {
		t.Fatal(err)
	}
	if len(msgs) != 3 || more {
		t.Fatalf("messages = %d more=%v", len(msgs), more)
	}
	if msgs[2].GetRole().String() != "ROLE_TOOL" {
		t.Fatalf("result message role = %v", msgs[2].GetRole())
	}
	if msgs[0].GetRole() != 0 && msgs[0].GetRole().String() != "ROLE_USER" {
		t.Fatalf("role0 = %v", msgs[0].GetRole())
	}
	var thinking, call, result, text int
	for _, p := range msgs[1].GetParts() {
		switch {
		case p.GetThinking() != nil:
			thinking++
		case p.GetToolCall() != nil:
			call++
			if p.GetToolCall().GetCallId() != "call-1" || p.GetToolCall().GetName() != "bash" {
				t.Fatalf("unexpected tool call: %+v", p.GetToolCall())
			}
			if p.GetToolCall().GetStatus().String() != "TOOL_CALL_STATUS_COMPLETED" {
				t.Fatalf("status = %v", p.GetToolCall().GetStatus())
			}
		case p.GetToolResult() != nil:
			result++
		case p.GetText() != nil:
			text++
		}
	}
	if thinking != 1 || call != 1 || result != 0 || text != 1 {
		t.Fatalf("parts thinking=%d call=%d result=%d text=%d", thinking, call, result, text)
	}
	if got := msgs[2].GetParts()[0].GetToolResult().GetOutput(); got != "a.txt" {
		t.Fatalf("result output = %q", got)
	}
	if msgs[1].GetModel() != "opencode/free" {
		t.Fatalf("model = %q", msgs[1].GetModel())
	}
}

func TestOpenCodeRegistryIntegration(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "opencode.db")
	createTestOpencodeDB(t, dbPath)
	reg := NewRegistry(map[string]ToolCfg{"opencode": {Root: dbPath}})
	if !reg.SupportsStructured("opencode") {
		t.Fatal("opencode must be structured")
	}
	entries, _, err := reg.ListHistory(context.Background(), "opencode", "", 10, "")
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 1 || entries[0].GetConversation().GetId() != "ses_real" {
		t.Fatalf("unexpected registry entries: %+v", entries)
	}
}
