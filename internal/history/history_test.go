package history

import (
	"context"
	"database/sql"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func createTestDevinDB(t *testing.T, dbPath string) {
	t.Helper()
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = db.Close()
	}()
	schema := `
	PRAGMA journal_mode=WAL;
	CREATE TABLE sessions (
		id TEXT PRIMARY KEY,
		working_directory TEXT NOT NULL,
		backend_type TEXT NOT NULL,
		model TEXT NOT NULL,
		agent_mode TEXT NOT NULL,
		created_at INTEGER NOT NULL,
		last_activity_at INTEGER NOT NULL,
		title TEXT,
		main_chain_id INTEGER,
		hidden INTEGER NOT NULL DEFAULT 0
	);
	CREATE TABLE message_nodes (
		row_id INTEGER PRIMARY KEY AUTOINCREMENT,
		session_id TEXT NOT NULL,
		node_id INTEGER NOT NULL,
		parent_node_id INTEGER,
		chat_message TEXT NOT NULL,
		created_at INTEGER NOT NULL
	);
	INSERT INTO sessions VALUES ('devin-conv-1', '/home/r/Scripts/demo', 'local', 'claude-opus', 'build', 1793440100, 1793440200, 'Devin demo', 4, 0);
	INSERT INTO sessions VALUES ('devin-hidden', '/home/r/Scripts/demo', 'local', 'claude-opus', 'build', 1793440100, 1793440200, 'Hidden', 1, 1);
	INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES
		('devin-conv-1', 1, NULL, '{"message_id":"dm1","role":"user","content":"Hello Devin"}', 1793440101),
		('devin-conv-1', 99, 1, '{"message_id":"dm_dead","role":"assistant","content":"Dead fork"}', 1793440102),
		('devin-conv-1', 2, 1, '{"message_id":"dm2","role":"assistant","content":"","thinking":{"thinking":"Plan"},"tool_calls":[{"id":"dtc1","name":"shell","arguments":"ls","kind":"exec"}]}', 1793440103),
		('devin-conv-1', 3, 2, '{"message_id":"dm3","role":"tool","tool_call_id":"dtc1","content":"ok"}', 1793440104),
		('devin-conv-1', 4, 3, '{"message_id":"dm4","role":"assistant","content":"All done."}', 1793440105);
	`
	if _, err := db.Exec(schema); err != nil {
		t.Fatal(err)
	}
}

func createTestAntigravityRoot(t *testing.T, root string) {
	t.Helper()
	convID := "agy-conv-1"
	subConvID := "agy-sub-1"
	for _, cid := range []string{convID, subConvID} {
		dir := filepath.Join(root, "brain", cid, ".system_generated", "logs")
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	dbPath := filepath.Join(root, "conversation_summaries.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = db.Close()
	}()
	schema := `
	PRAGMA journal_mode=WAL;
	CREATE TABLE conversation_summaries (
		conversation_id text PRIMARY KEY,
		title text NOT NULL DEFAULT "",
		preview text NOT NULL DEFAULT "",
		step_count integer NOT NULL DEFAULT 0,
		last_modified_time datetime NOT NULL,
		workspace_uris text NOT NULL,
		parent_conversation_id text NOT NULL DEFAULT ""
	);
	INSERT INTO conversation_summaries VALUES
		('agy-conv-1', 'Inspect agy chat parser', 'Done!', 4, '2026-11-25 15:10:23.759842038+00:00', '["file:///home/r/Scripts/demo"]', ''),
		('agy-sub-1', 'Subagent helper', 'Done', 1, '2026-11-25 15:10:24.000000000+00:00', '["file:///home/r/Scripts/demo"]', 'agy-conv-1');
	`
	if _, err := db.Exec(schema); err != nil {
		t.Fatal(err)
	}
	mainLines := strings.Join([]string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:00Z","content":"<USER_REQUEST>\nHello agy\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\ntime: now\n</ADDITIONAL_METADATA>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:05Z","model":"gemini-4-neon-high","thinking":"Check files","tool_calls":[{"name":"read_file","args":{"Path":"main.go"}}]}`,
		`{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:06Z","content":"package main"}`,
		`{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:10Z","model":"gemini-4-neon-high","content":"Done!"}`,
	}, "\n") + "\n"
	if err := os.WriteFile(filepath.Join(root, "brain", convID, ".system_generated", "logs", "transcript.jsonl"), []byte(mainLines), 0o600); err != nil {
		t.Fatal(err)
	}
	subLine := `{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:01Z","content":"<USER_REQUEST>\nSub task\n</USER_REQUEST>"}` + "\n"
	if err := os.WriteFile(filepath.Join(root, "brain", subConvID, ".system_generated", "logs", "transcript.jsonl"), []byte(subLine), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestProvidersTable(t *testing.T) {
	ctx := context.Background()
	devinDB := filepath.Join(t.TempDir(), "sessions.db")
	createTestDevinDB(t, devinDB)
	agyRoot := t.TempDir()
	createTestAntigravityRoot(t, agyRoot)

	cases := []struct {
		name      string
		parser    Parser
		root      string
		convID    string
		wantCount int
		wantTitle string
		wantPrev  string
	}{
		{
			name:      "codex",
			parser:    CodexParser{},
			root:      filepath.Join("testdata", "codex"),
			convID:    "codex-conv-1",
			wantCount: 5,
			wantTitle: "Explain main.go please",
			wantPrev:  "It prints hello.",
		},
		{
			name:      "claude",
			parser:    ClaudeParser{},
			root:      filepath.Join("testdata", "claude"),
			convID:    "claude-conv-1",
			wantCount: 4,
			wantTitle: "Fix auth bug",
			wantPrev:  "Auth looks good.",
		},
		{
			name:      "pi",
			parser:    PiParser{},
			root:      filepath.Join("testdata", "pi"),
			convID:    "pi-conv-1",
			wantCount: 4,
			wantTitle: "List files",
			wantPrev:  "Found go.mod and main.go.",
		},
		{
			name:      "devin",
			parser:    DevinParser{},
			root:      devinDB,
			convID:    "devin-conv-1",
			wantCount: 4,
			wantTitle: "Devin demo",
			wantPrev:  "All done.",
		},
		{
			name:      "antigravity",
			parser:    AntigravityParser{},
			root:      agyRoot,
			convID:    "agy-conv-1",
			wantCount: 4,
			wantTitle: "Inspect agy chat parser",
			wantPrev:  "Done!",
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			entries, err := tc.parser.List(ctx, tc.root)
			if err != nil {
				t.Fatal(err)
			}
			if len(entries) != 1 {
				t.Fatalf("List got %d entries, want 1", len(entries))
			}
			e := entries[0]
			if e.Conversation.Id != tc.convID || e.Title != tc.wantTitle || e.Preview != tc.wantPrev {
				t.Fatalf("entry mismatch: %+v", e)
			}
			if e.Cwd != "/home/r/Scripts/demo" {
				t.Fatalf("unexpected cwd: %q", e.Cwd)
			}
			if e.CreatedUnixMs < 1_000_000_000_000 {
				t.Fatalf("expected unix ms, got %d", e.CreatedUnixMs)
			}

			h, err := tc.parser.Find(ctx, tc.root, tc.convID)
			if err != nil {
				t.Fatal(err)
			}
			msgs, more, err := tc.parser.Messages(ctx, h, 0, 0, 100)
			if err != nil {
				t.Fatal(err)
			}
			if more || len(msgs) != tc.wantCount {
				t.Fatalf("Messages got %d (more=%v), want %d", len(msgs), more, tc.wantCount)
			}
			for i, m := range msgs {
				if m.Seq != uint64(i+1) {
					t.Fatalf("seq[%d] = %d, want %d", i, m.Seq, i+1)
				}
			}

			// Verify pagination with afterSeq and limit.
			page, hasMore, err := tc.parser.Messages(ctx, h, 1, 0, 2)
			if err != nil {
				t.Fatal(err)
			}
			if !hasMore || len(page) != 2 || page[0].Seq != 2 || page[1].Seq != 3 {
				t.Fatalf("pagination mismatch: len=%d more=%v", len(page), hasMore)
			}
		})
	}
}

func TestCodexWatchAppendAndTruncateReset(t *testing.T) {
	tmp := t.TempDir()
	src, err := os.ReadFile(filepath.Join("testdata", "codex", "2026", "11", "23", "rollout-20261123-codex-conv-1.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	fPath := filepath.Join(tmp, "rollout-codex-conv-1.jsonl")
	if err := os.WriteFile(fPath, src, 0o600); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	p := CodexParser{}
	ch, err := p.Watch(ctx, Handle{Provider: "codex", ConversationID: "codex-conv-1", Path: fPath})
	if err != nil {
		t.Fatal(err)
	}

	// Append a new message and verify event arrives <200ms (allow generous 500ms in CI).
	f, err := os.OpenFile(fPath, os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = f.WriteString(`{"timestamp":"2026-11-23T10:00:08Z","type":"response_item","payload":{"type":"message","id":"m3","role":"user","content":[{"type":"input_text","text":"Next question"}]}}` + "\n")
	_ = f.Close()

	select {
	case ev := <-ch:
		if ev.Reset || ev.Message == nil || ev.Message.Seq != 6 {
			t.Fatalf("expected seq 6 message event, got %+v", ev)
		}
	case <-time.After(500 * time.Millisecond):
		t.Fatal("timed out waiting for append event")
	}

	// Truncate and rewrite -> expect Reset followed by new msg seq 1.
	rewritten := `{"timestamp":"2026-11-23T10:00:00Z","type":"session_meta","payload":{"id":"codex-conv-1","cwd":"/home/r/Scripts/demo"}}` + "\n" +
		`{"timestamp":"2026-11-23T10:01:00Z","type":"response_item","payload":{"type":"message","id":"m_new","role":"user","content":[{"type":"input_text","text":"Fresh"}]}}` + "\n"
	if err := os.WriteFile(fPath, []byte(rewritten), 0o600); err != nil {
		t.Fatal(err)
	}

	var gotReset, gotMsg bool
	deadline := time.After(500 * time.Millisecond)
	for !gotReset || !gotMsg {
		select {
		case ev := <-ch:
			if ev.Reset {
				gotReset = true
			} else if ev.Message != nil && ev.Message.Seq == 1 && ev.Message.Id == "m_new" {
				gotMsg = true
			}
		case <-deadline:
			t.Fatalf("timed out waiting for reset+msg (reset=%v msg=%v)", gotReset, gotMsg)
		}
	}
}

func TestDevinWatchMainChainSwitchReset(t *testing.T) {
	dbPath := filepath.Join(t.TempDir(), "sessions.db")
	createTestDevinDB(t, dbPath)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	p := DevinParser{}
	ch, err := p.Watch(ctx, Handle{Provider: "devin", ConversationID: "devin-conv-1", Path: dbPath})
	if err != nil {
		t.Fatal(err)
	}

	// Switch main_chain_id to the alternate fork node 99 -> must emit Reset + dm_dead.
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = db.Close()
	}()
	if _, err := db.Exec(`UPDATE sessions SET main_chain_id = 99 WHERE id = 'devin-conv-1'`); err != nil {
		t.Fatal(err)
	}

	var gotReset, gotForkMsg bool
	deadline := time.After(800 * time.Millisecond)
	for !gotReset || !gotForkMsg {
		select {
		case ev := <-ch:
			if ev.Reset {
				gotReset = true
			} else if ev.Message != nil && ev.Message.Id == "dm_dead" && ev.Message.Seq == 2 {
				gotForkMsg = true
			}
		case <-deadline:
			t.Fatalf("timed out waiting for devin main_chain_id switch (reset=%v msg=%v)", gotReset, gotForkMsg)
		}
	}
}

func TestRegistryListsHistoryBeyondFormerScanCap(t *testing.T) {
	root := t.TempDir()
	const count = 251
	for i := 0; i < count; i++ {
		id := "pi-" + strconv.Itoa(i)
		content := `{"type":"session","id":"` + id + `","cwd":"/repo","timestamp":"2026-12-01T00:00:00Z"}` + "\n" +
			`{"type":"message","id":"u1","parentId":"","timestamp":"2026-12-01T00:00:01Z","message":{"role":"user","content":"hello"}}` + "\n"
		if err := os.WriteFile(filepath.Join(root, id+".jsonl"), []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	empty := t.TempDir()
	reg := NewRegistry(map[string]ToolCfg{
		"pi":          {Root: root},
		"codex":       {Root: empty},
		"claude":      {Root: empty},
		"omp":         {Root: empty},
		"devin":       {Root: filepath.Join(empty, "devin.db")},
		"antigravity": {Root: empty},
		"grok":        {Root: empty},
	})
	first, next, err := reg.ListHistory(context.Background(), "pi", "", 200, "")
	if err != nil {
		t.Fatal(err)
	}
	if len(first) != 200 || next == "" {
		t.Fatalf("first page = %d entries, next=%q", len(first), next)
	}
	second, next, err := reg.ListHistory(context.Background(), "pi", "", 200, next)
	if err != nil {
		t.Fatal(err)
	}
	if len(second) != count-200 || next != "" {
		t.Fatalf("second page = %d entries, next=%q", len(second), next)
	}
}

func TestRegistryAndAntigravity(t *testing.T) {
	empty := t.TempDir()
	reg := NewRegistry(map[string]ToolCfg{
		"codex":       {Root: filepath.Join("testdata", "codex")},
		"claude":      {Root: filepath.Join(empty, "claude")},
		"pi":          {Root: filepath.Join("testdata", "pi")},
		"omp":         {Root: filepath.Join(empty, "omp")},
		"devin":       {Root: filepath.Join(empty, "devin.db")},
		"antigravity": {Root: filepath.Join(empty, "agy")},
		"grok":        {Root: filepath.Join(empty, "grok")},
	})
	if !reg.SupportsStructured("codex") || !reg.SupportsStructured("antigravity") || !reg.SupportsStructured("agy") || !reg.SupportsStructured("omp") || !reg.SupportsStructured("grok") {
		t.Fatalf("unexpected structured support flags")
	}
	entries, _, err := reg.ListHistory(context.Background(), "", "", 50, "")
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 2 || entries[0].Tool != "pi" || entries[1].Tool != "codex" {
		t.Fatalf("unexpected sorted history: %+v", entries)
	}
	msgs, _, err := reg.GetMessages(context.Background(), "codex", "codex-conv-1", 0, 10)
	if err != nil || len(msgs) != 5 {
		t.Fatalf("GetMessages = (%d, %v)", len(msgs), err)
	}
	if msgs[0].Role != sidekickv1.Role_ROLE_USER {
		t.Fatalf("unexpected first role: %v", msgs[0].Role)
	}

	agyRoot := t.TempDir()
	createTestAntigravityRoot(t, agyRoot)
	agyReg := NewRegistry(map[string]ToolCfg{
		"codex":       {Root: filepath.Join(empty, "codex")},
		"claude":      {Root: filepath.Join(empty, "claude")},
		"pi":          {Root: filepath.Join(empty, "pi")},
		"omp":         {Root: filepath.Join(empty, "omp")},
		"devin":       {Root: filepath.Join(empty, "devin.db")},
		"antigravity": {Root: agyRoot},
		"grok":        {Root: filepath.Join(empty, "grok")},
	})
	agyMsgs, _, err := agyReg.GetMessages(context.Background(), "agy", "agy-conv-1", 0, 10)
	if err != nil || len(agyMsgs) != 4 {
		t.Fatalf("agy GetMessages = (%d, %v)", len(agyMsgs), err)
	}
	if agyMsgs[0].Parts[0].GetText().GetText() != "Hello agy" {
		t.Fatalf("unexpected extracted user prompt: %q", agyMsgs[0].Parts[0].GetText().GetText())
	}
	if agyMsgs[1].Parts[0].GetThinking().GetText() != "Check files" {
		t.Fatalf("expected thinking part in agy PLANNER_RESPONSE")
	}
	if agyMsgs[2].Role != sidekickv1.Role_ROLE_TOOL {
		t.Fatalf("expected ROLE_TOOL for GENERIC step, got %v", agyMsgs[2].Role)
	}
	if gotID := agyMsgs[2].Parts[0].GetToolResult().GetCallId(); gotID != "step-1-tc-0" {
		t.Fatalf("expected paired CallId step-1-tc-0, got %q", gotID)
	}
	if agyMsgs[2].Parts[0].GetToolResult().GetOutput() != "package main" {
		t.Fatalf("expected tool result part from GENERIC step")
	}
}

func TestAntigravityOrderingAndToolResultPairing(t *testing.T) {
	lines := []string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-25T15:10:00Z","content":"<USER_REQUEST>\nInspect project\n</USER_REQUEST>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:02Z","model":"gemini-4","thinking":"Need two reads","content":"Checking two files first.","tool_calls":[{"name":"read_file","args":{"Path":"a.go"}},{"name":"read_file","args":{"Path":"b.go"}}]}`,
		`{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:03Z","content":"package a"}`,
		`{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:04Z","content":"package b"}`,
		// Interrupted step with 1 tool call and 0 GENERIC outputs must not shift pairing for step 5.
		`{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:05Z","model":"gemini-4","tool_calls":[{"name":"run_command","args":{"CommandLine":"sleep 10"}}]}`,
		`{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-25T15:10:06Z","model":"gemini-4","content":"Running replacement command.","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo ok"}}]}`,
		`{"step_index":6,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-25T15:10:07Z","content":"ok"}`,
	}
	path := filepath.Join(t.TempDir(), "transcript.jsonl")
	if err := os.WriteFile(path, []byte(strings.Join(lines, "\n")+"\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	msgs, _, _, _, err := parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(msgs) != 7 {
		t.Fatalf("got %d messages, want 7", len(msgs))
	}

	// Step 1 must emit parts in order: Thinking -> Text -> ToolCall(0) -> ToolCall(1).
	p1 := msgs[1].Parts
	if len(p1) != 4 {
		t.Fatalf("step 1 parts len = %d, want 4", len(p1))
	}
	if p1[0].GetThinking().GetText() != "Need two reads" {
		t.Fatalf("part[0] = %+v, want Thinking", p1[0])
	}
	if p1[1].GetText().GetText() != "Checking two files first." {
		t.Fatalf("part[1] = %+v, want Text", p1[1])
	}
	if p1[2].GetToolCall().GetCallId() != "step-1-tc-0" || p1[3].GetToolCall().GetCallId() != "step-1-tc-1" {
		t.Fatalf("unexpected tool call ids: %q, %q", p1[2].GetToolCall().GetCallId(), p1[3].GetToolCall().GetCallId())
	}

	// Steps 2 & 3 pair FIFO with step-1-tc-0 and step-1-tc-1 under ROLE_TOOL.
	if msgs[2].Role != sidekickv1.Role_ROLE_TOOL || msgs[2].Parts[0].GetToolResult().GetCallId() != "step-1-tc-0" {
		t.Fatalf("step 2 = (role=%v, callId=%q)", msgs[2].Role, msgs[2].Parts[0].GetToolResult().GetCallId())
	}
	if msgs[3].Role != sidekickv1.Role_ROLE_TOOL || msgs[3].Parts[0].GetToolResult().GetCallId() != "step-1-tc-1" {
		t.Fatalf("step 3 = (role=%v, callId=%q)", msgs[3].Role, msgs[3].Parts[0].GetToolResult().GetCallId())
	}

	// Step 6 pairs with step-5-tc-0, unaffected by interrupted step 4.
	if msgs[6].Role != sidekickv1.Role_ROLE_TOOL || msgs[6].Parts[0].GetToolResult().GetCallId() != "step-5-tc-0" {
		t.Fatalf("step 6 = (role=%v, callId=%q), want step-5-tc-0", msgs[6].Role, msgs[6].Parts[0].GetToolResult().GetCallId())
	}
}

func TestPaginateMessagesBeforeWindow(t *testing.T) {
	msgs := make([]*sidekickv1.Message, 0, 10)
	for i := 1; i <= 10; i++ {
		msgs = append(msgs, &sidekickv1.Message{Seq: uint64(i)})
	}
	seqs := func(in []*sidekickv1.Message) []uint64 {
		out := make([]uint64, len(in))
		for i, m := range in {
			out[i] = m.Seq
		}
		return out
	}
	eq := func(got, want []uint64) bool {
		if len(got) != len(want) {
			return false
		}
		for i := range got {
			if got[i] != want[i] {
				return false
			}
		}
		return true
	}

	// First paint: no cursors returns the newest page, oldest-first, so the client can render the
	// tail of a long transcript without downloading all of it.
	page, more := paginateMessagesBefore(msgs, 0, 0, 4)
	if want := []uint64{7, 8, 9, 10}; !eq(seqs(page), want) || !more {
		t.Fatalf("tail page = %v more=%v, want %v more=true", seqs(page), more, want)
	}

	// Backfill: before_seq walks backwards one page at a time.
	page, more = paginateMessagesBefore(msgs, 0, 7, 3)
	if want := []uint64{4, 5, 6}; !eq(seqs(page), want) || !more {
		t.Fatalf("backfill page = %v more=%v, want %v more=true", seqs(page), more, want)
	}

	// Oldest page reports no more history behind it.
	page, more = paginateMessagesBefore(msgs, 0, 4, 5)
	if want := []uint64{1, 2, 3}; !eq(seqs(page), want) || more {
		t.Fatalf("first page = %v more=%v, want %v more=false", seqs(page), more, want)
	}

	// Forward cursor still means the live tail: seq > after_seq.
	page, more = paginateMessagesBefore(msgs, 8, 0, 5)
	if want := []uint64{9, 10}; !eq(seqs(page), want) || more {
		t.Fatalf("forward page = %v more=%v, want %v more=false", seqs(page), more, want)
	}

	// Empty transcript must not panic or report phantom history.
	page, more = paginateMessagesBefore(nil, 0, 0, 10)
	if len(page) != 0 || more {
		t.Fatalf("empty page = %v more=%v", seqs(page), more)
	}
}

func TestGetMessagesPageLatestSeqAbove500AndCache(t *testing.T) {
	root := t.TempDir()
	proj := filepath.Join(root, "-tmp-proj")
	if err := os.MkdirAll(proj, 0o755); err != nil {
		t.Fatal(err)
	}
	var sb strings.Builder
	sb.WriteString(`{"type":"session","id":"pi-big-1","cwd":"/tmp/proj","timestamp":"2026-12-01T00:00:00Z"}` + "\n")
	parent := ""
	for i := 1; i <= 550; i++ {
		id := "n-" + strconv.Itoa(i)
		sb.WriteString(`{"type":"message","id":"` + id + `","parentId":"` + parent + `","timestamp":"2026-12-01T00:00:01Z","message":{"role":"user","content":"msg ` + strconv.Itoa(i) + `"}}` + "\n")
		parent = id
	}
	tpath := filepath.Join(proj, "2026-12-01_pi-big-1.jsonl")
	if err := os.WriteFile(tpath, []byte(sb.String()), 0o600); err != nil {
		t.Fatal(err)
	}

	reg := NewRegistry(map[string]ToolCfg{"pi": {Root: root}})
	ctx := context.Background()

	// Tail page returns newest 40 messages and latestSeq == 550.
	msgs, more, latest, cwd, err := reg.GetMessagesPage(ctx, "pi", "pi-big-1", 0, 0, 40)
	if err != nil {
		t.Fatalf("GetMessagesPage: %v", err)
	}
	if len(msgs) != 40 || !more || latest != 550 || cwd != "/tmp/proj" {
		t.Fatalf("got len=%d more=%v latest=%d cwd=%q", len(msgs), more, latest, cwd)
	}

	// Incremental sync at latestSeq == 550 must report latestSeq == 550 (never < 550),
	// preventing false reset=true wipes on conversations longer than 500 messages.
	inc, incMore, incLatest, _, err := reg.GetMessagesPage(ctx, "pi", "pi-big-1", 550, 0, 500)
	if err != nil {
		t.Fatalf("GetMessagesPage incremental: %v", err)
	}
	if len(inc) != 0 || incMore || incLatest != 550 {
		t.Fatalf("incremental got len=%d more=%v latest=%d, want 0/false/550", len(inc), incMore, incLatest)
	}
}

func TestAntigravityDeduplicatesStepIndexAndDefersToolCompletionUntilGeneric(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "transcript.jsonl")

	// Phase 1: PLANNER_RESPONSE written twice for step_index=1 (with status=DONE before GENERIC runs).
	initial := strings.Join([]string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-01T15:00:00Z","content":"<USER_REQUEST>\nFix bug\n</USER_REQUEST>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","created_at":"2026-12-01T15:00:01Z","model":"gemini-3-pro","thinking":"Checking"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T15:00:02Z","model":"gemini-3-pro","thinking":"Checking","tool_calls":[{"name":"edit_file","args":{"Path":"a.go"}}]}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}

	msgs, _, _, _, err := parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(msgs) != 2 {
		t.Fatalf("phase 1 len = %d, want 2 (dedup step_index=1)", len(msgs))
	}
	var tc *sidekickv1.ToolCallPart
	for _, p := range msgs[1].Parts {
		if c := p.GetToolCall(); c != nil {
			tc = c
		}
	}
	if tc == nil || tc.Status != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("tool call before GENERIC status = %v, want RUNNING", tc.GetStatus())
	}

	// Phase 2: Append GENERIC output -> deduplicated step count becomes 3 and tool transitions to COMPLETED.
	if f, err := os.OpenFile(path, os.O_APPEND|os.O_WRONLY, 0o600); err != nil {
		t.Fatal(err)
	} else {
		_, _ = f.WriteString(`{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-01T15:00:03Z","content":"Edited a.go"}` + "\n")
		_ = f.Close()
	}

	msgs, _, _, _, err = parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(msgs) != 3 {
		t.Fatalf("phase 2 len = %d, want 3", len(msgs))
	}
	var tcDone *sidekickv1.ToolCallPart
	for _, p := range msgs[1].Parts {
		if c := p.GetToolCall(); c != nil {
			tcDone = c
		}
	}
	if tcDone == nil || tcDone.Status != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("tool call after GENERIC status = %v, want COMPLETED", tcDone.GetStatus())
	}
}

func TestReconcileToolCallStatusesAcrossProviders(t *testing.T) {
	dir := t.TempDir()

	// Claude: in-flight tool_use stays RUNNING, then flips to FAILED when ROLE_USER tool_result has is_error=true.
	claudePath := filepath.Join(dir, "claude.jsonl")
	claudeRunning := strings.Join([]string{
		`{"type":"user","uuid":"u1","sessionId":"c1","timestamp":"2026-12-01T15:00:00Z","message":{"role":"user","content":"Check"}}`,
		`{"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-12-01T15:00:01Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"tool_use","id":"tu-1","name":"bash","input":{"command":"ls"}}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(claudePath, []byte(claudeRunning), 0o600); err != nil {
		t.Fatal(err)
	}
	cp, err := parseClaudeFile(claudePath)
	if err != nil {
		t.Fatal(err)
	}
	if st := cp.msgs[1].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("claude running status = %v, want RUNNING", st)
	}
	claudeDone := claudeRunning + `{"type":"user","uuid":"u2","parentUuid":"a1","timestamp":"2026-12-01T15:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu-1","content":"boom","is_error":true}]}}` + "\n"
	if err := os.WriteFile(claudePath, []byte(claudeDone), 0o600); err != nil {
		t.Fatal(err)
	}
	cp, err = parseClaudeFile(claudePath)
	if err != nil {
		t.Fatal(err)
	}
	if st := cp.msgs[1].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED {
		t.Fatalf("claude error status = %v, want FAILED", st)
	}

	// Codex: parallel function_calls stay RUNNING even if payload status="completed" until each output arrives.
	codexPath := filepath.Join(dir, "codex.jsonl")
	codexMid := strings.Join([]string{
		`{"timestamp":"2026-12-01T15:00:00Z","type":"session_meta","payload":{"id":"cx1","cwd":"/repo"}}`,
		`{"timestamp":"2026-12-01T15:00:01Z","type":"response_item","payload":{"type":"function_call","name":"read_file","arguments":"{\"path\":\"a\"}","call_id":"call-1","status":"completed"}}`,
		`{"timestamp":"2026-12-01T15:00:01Z","type":"response_item","payload":{"type":"function_call","name":"read_file","arguments":"{\"path\":\"b\"}","call_id":"call-2","status":"completed"}}`,
		`{"timestamp":"2026-12-01T15:00:02Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call-1","output":"ok a"}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(codexPath, []byte(codexMid), 0o600); err != nil {
		t.Fatal(err)
	}
	cxp, err := parseCodexFile(codexPath)
	if err != nil {
		t.Fatal(err)
	}
	if st := cxp.msgs[0].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("codex call-1 status = %v, want COMPLETED", st)
	}
	if st := cxp.msgs[1].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("codex call-2 status = %v, want RUNNING", st)
	}

	// Pi: toolCall remains RUNNING until toolResult arrives.
	piPath := filepath.Join(dir, "pi.jsonl")
	piRunning := strings.Join([]string{
		`{"type":"session","id":"p1","cwd":"/repo"}`,
		`{"type":"message","id":"m1","parentId":"","timestamp":"2026-12-01T15:00:01Z","message":{"role":"assistant","model":"sonnet","content":[{"type":"toolCall","id":"pi-tc-1","name":"edit","arguments":{"path":"a.go"}}]}}`,
	}, "\n") + "\n"
	if err := os.WriteFile(piPath, []byte(piRunning), 0o600); err != nil {
		t.Fatal(err)
	}
	pp, err := parsePiFile(piPath)
	if err != nil {
		t.Fatal(err)
	}
	if st := pp.msgs[0].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("pi running status = %v, want RUNNING", st)
	}
	piDone := piRunning + `{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-01T15:00:02Z","message":{"role":"toolResult","toolCallId":"pi-tc-1","content":[{"type":"text","text":"ok"}]}}` + "\n"
	if err := os.WriteFile(piPath, []byte(piDone), 0o600); err != nil {
		t.Fatal(err)
	}
	pp, err = parsePiFile(piPath)
	if err != nil {
		t.Fatal(err)
	}
	if st := pp.msgs[0].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("pi completed status = %v, want COMPLETED", st)
	}

	// Devin: reconciler keeps ToolCall RUNNING before ROLE_TOOL and marks COMPLETED after ROLE_TOOL.
	devinMsgs := []*sidekickv1.Message{
		{
			Seq:  1,
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
					CallId: "dv-1",
					Name:   "edit_file",
					Status: sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
				}},
			}},
		},
	}
	reconcileToolCallStatuses(devinMsgs)
	if st := devinMsgs[0].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("devin before result = %v, want RUNNING", st)
	}
	devinMsgs = append(devinMsgs, &sidekickv1.Message{
		Seq:  2,
		Role: sidekickv1.Role_ROLE_TOOL,
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
				CallId: "dv-1",
				Output: "ok",
			}},
		}},
	})
	reconcileToolCallStatuses(devinMsgs)
	if st := devinMsgs[0].Parts[0].GetToolCall().GetStatus(); st != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("devin after result = %v, want COMPLETED", st)
	}
}

func TestAntigravityBackgroundRunningGenericFinalizesOnSubsequentStep(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "transcript.jsonl")

	// Phase 1: PLANNER_RESPONSE emits 2 run_command calls; GENERIC DONE + GENERIC RUNNING.
	phase1 := strings.Join([]string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-01T15:00:00Z","content":"<USER_REQUEST>\nBuild\n</USER_REQUEST>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T15:00:01Z","model":"gemini-3-pro","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo ok"}},{"name":"run_command","args":{"CommandLine":"./gradlew test"}}]}`,
		`{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-01T15:00:02Z","content":"ok"}`,
		`{"step_index":3,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-01T15:00:03Z","content":"Tool is running as a background task"}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(phase1), 0o600); err != nil {
		t.Fatal(err)
	}
	msgs, _, _, _, err := parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	tc0 := msgs[1].Parts[0].GetToolCall()
	tc1 := msgs[1].Parts[1].GetToolCall()
	if tc0.Status != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("tc-0 status = %v, want COMPLETED", tc0.Status)
	}
	if tc1.Status != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING {
		t.Fatalf("tc-1 background RUNNING status = %v, want RUNNING before subsequent step", tc1.Status)
	}

	// Phase 2: Background SYSTEM_MESSAGE arrives -> tc-1 must finalize to COMPLETED.
	phase2 := phase1 + `{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-01T15:00:10Z","content":"finished"}` + "\n"
	if err := os.WriteFile(path, []byte(phase2), 0o600); err != nil {
		t.Fatal(err)
	}
	msgs, _, _, _, err = parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	if got := msgs[1].Parts[1].GetToolCall().GetStatus(); got != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("tc-1 after SYSTEM_MESSAGE status = %v, want COMPLETED", got)
	}

	// Phase 3: New turn with GENERIC status="ERROR" (and no error object) must mark FAILED.
	phase3 := phase2 + strings.Join([]string{
		`{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T15:00:11Z","model":"gemini-3-pro","tool_calls":[{"name":"run_command","args":{"CommandLine":"false"}}]}`,
		`{"step_index":6,"source":"MODEL","type":"GENERIC","status":"ERROR","created_at":"2026-12-01T15:00:12Z","content":"exit 1"}`,
	}, "\n") + "\n"
	if err := os.WriteFile(path, []byte(phase3), 0o600); err != nil {
		t.Fatal(err)
	}
	msgs, _, _, _, err = parseAntigravityTranscript(path)
	if err != nil {
		t.Fatal(err)
	}
	var lastCall *sidekickv1.ToolCallPart
	for _, m := range msgs {
		for _, p := range m.Parts {
			if tc := p.GetToolCall(); tc != nil {
				lastCall = tc
			}
		}
	}
	if lastCall == nil || lastCall.Status != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED {
		t.Fatalf("GENERIC status=ERROR call status = %v, want FAILED", lastCall.GetStatus())
	}
}
