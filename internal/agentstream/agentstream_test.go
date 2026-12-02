package agentstream

import (
	"context"
	"database/sql"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/history"
	_ "modernc.org/sqlite"
)

func waitForEvent(t *testing.T, ch <-chan Event, timeout time.Duration, pred func(Event) bool) Event {
	t.Helper()
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	for {
		select {
		case ev, ok := <-ch:
			if !ok {
				t.Fatal("agentstream channel closed before expected event")
			}
			if pred(ev) {
				return ev
			}
		case <-timer.C:
			t.Fatal("timed out waiting for expected agentstream event")
		}
	}
}

func appendLine(t *testing.T, path, line string) {
	t.Helper()
	f, err := os.OpenFile(path, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = f.Close() }()
	if _, err := f.WriteString(line + "\n"); err != nil {
		t.Fatal(err)
	}
}

func TestRegistryCoversAllFiveAgentsAndAliases(t *testing.T) {
	reg := NewRegistry()
	cases := map[string]string{
		"pi":          "pi",
		"codex":       "codex",
		"claude":      "claude",
		"antigravity": "antigravity",
		"agy":         "antigravity",
		"devin":       "devin",
	}
	for input, want := range cases {
		a, ok := reg.Adapter(input)
		if !ok {
			t.Fatalf("expected adapter for %q", input)
		}
		if a.Tool() != want {
			t.Fatalf("adapter(%q).Tool() = %q, want %q", input, a.Tool(), want)
		}
	}
}

func TestPiAdapterNativeTokenStreamingAndCommit(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	tmp := t.TempDir()
	convID := "pi-conv-native-1"
	sessPath := filepath.Join(tmp, "2026-11-27_"+convID+".jsonl")
	controlPath := filepath.Join(tmp, "state", "pi", convID+".json")
	eventsPath := filepath.Join(tmp, "state", "pi", convID+".events.jsonl")
	_ = os.MkdirAll(filepath.Dir(controlPath), 0o755)

	appendLine(t, sessPath, `{"type":"session","version":3,"id":"`+convID+`","timestamp":"2026-11-27T00:00:00Z","cwd":"/repo"}`)

	reg := NewRegistry()
	ch, err := reg.Watch(ctx, "pi", WatchRequest{
		Handle:      history.Handle{Provider: "pi", ConversationID: convID, Path: sessPath, Cwd: "/repo", Resumable: true},
		Parser:      history.PiParser{},
		ControlPath: controlPath,
	})
	if err != nil {
		t.Fatal(err)
	}

	// Emit native pi-sidekick.ts sideband events: live thinking -> live text_delta.
	appendLine(t, eventsPath, `{"type":"agent_start","model":"deepseek/deepseek-v4.1-flash"}`)
	appendLine(t, eventsPath, `{"type":"message_start","role":"assistant","model":"deepseek/deepseek-v4.1-flash"}`)
	appendLine(t, eventsPath, `{"type":"thinking_start","contentIndex":0,"model":"deepseek/deepseek-v4.1-flash"}`)
	appendLine(t, eventsPath, `{"type":"thinking_delta","contentIndex":0,"delta":"先分析用户意图","model":"deepseek/deepseek-v4.1-flash"}`)

	thinkEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Thinking == "先分析用户意图" && e.Draft.Text == ""
	})
	if thinkEv.Draft.Model != "deepseek/deepseek-v4.1-flash" {
		t.Fatalf("unexpected model: %q", thinkEv.Draft.Model)
	}

	appendLine(t, eventsPath, `{"type":"text_delta","contentIndex":1,"delta":"「女孩」","model":"deepseek/deepseek-v4.1-flash"}`)

	ev1 := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Text == "「女孩」"
	})
	if ev1.Draft.Model != "deepseek/deepseek-v4.1-flash" {
		t.Fatalf("unexpected model: %q", ev1.Draft.Model)
	}

	appendLine(t, eventsPath, `{"type":"text_delta","contentIndex":1,"delta":"这个词太短。","model":"deepseek/deepseek-v4.1-flash"}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Text == "「女孩」这个词太短。"
	})

	// Pi opens ask_user_question -> ui_prompt_start clears active streaming draft immediately.
	appendLine(t, eventsPath, `{"type":"toolcall_start","id":"call_q1","toolName":"ask_user_question","model":"deepseek/deepseek-v4.1-flash"}`)
	appendLine(t, eventsPath, `{"type":"ui_prompt_start","kind":"select"}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active && e.Draft.Text == ""
	})

	// Pi persists authoritative structured message to JSONL transcript.
	appendLine(t, sessPath, `{"type":"message","id":"m1","parentId":null,"timestamp":"2026-11-27T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"女孩"}]}}`)
	appendLine(t, sessPath, `{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-11-27T00:00:02Z","message":{"role":"assistant","model":"deepseek/deepseek-v4.1-flash","content":[{"type":"thinking","thinking":"先确认用户意图"},{"type":"text","text":"「女孩」这个词太短。"},{"type":"toolCall","id":"call_q1","name":"ask_user_question","arguments":{"questions":[{"header":"意图","question":"你想做什么？","options":[{"label":"生成图片","description":"画图"}]}]}}]}}`)

	asstEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_ASSISTANT
	})
	if len(asstEv.Message.Parts) != 3 {
		t.Fatalf("expected 3 structured parts (thinking, text, toolCall), got %d", len(asstEv.Message.Parts))
	}
}

func TestCodexAdapterStructuredEventsAndLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	tmp := t.TempDir()
	rollout := filepath.Join(tmp, "rollout-2026-11-27-codex-1.jsonl")
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:00Z","type":"session_meta","payload":{"id":"codex-1","cwd":"/repo"}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:00Z","type":"turn_context","payload":{"model":"gpt-5.4"}}`)
	// Developer & harness environment messages must be filtered out completely.
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:00Z","type":"response_item","payload":{"type":"message","id":"sys1","role":"developer","content":[{"type":"input_text","text":"You are Codex..."}]}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:00Z","type":"response_item","payload":{"type":"message","id":"env1","role":"user","content":[{"type":"input_text","text":"<environment_context><cwd>/repo</cwd></environment_context>"}]}}`)

	reg := NewRegistry()
	ch, err := reg.Watch(ctx, "codex", WatchRequest{
		Handle: history.Handle{Provider: "codex", ConversationID: "codex-1", Path: rollout, Cwd: "/repo", Resumable: true},
		Parser: history.CodexParser{},
	})
	if err != nil {
		t.Fatal(err)
	}

	// Simulate live turn: task_started -> user prompt -> tool call -> assistant reply -> task_complete.
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:01Z","type":"event_msg","payload":{"type":"task_started"}}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Text == ""
	})

	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:01Z","type":"response_item","payload":{"type":"message","id":"u1","role":"user","content":[{"type":"input_text","text":"检查测试"}]}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:02Z","type":"response_item","payload":{"type":"function_call","id":"fc1","call_id":"call_1","name":"exec_command","arguments":{"cmd":"go test ./..."}}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:03Z","type":"response_item","payload":{"type":"function_call_output","id":"fo1","call_id":"call_1","output":"ok"}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:04Z","type":"response_item","payload":{"type":"message","id":"a1","role":"assistant","content":[{"type":"output_text","text":"全部测试通过。"}]}}`)
	appendLine(t, rollout, `{"timestamp":"2026-11-27T00:00:04Z","type":"event_msg","payload":{"type":"task_complete"}}`)

	msgEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_ASSISTANT && messageHasText(e.Message)
	})
	if msgEv.Message.Parts[0].GetText().GetText() != "全部测试通过。" {
		t.Fatalf("unexpected assistant text: %+v", msgEv.Message.Parts)
	}
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active
	})
}

func TestClaudeAdapterStructuredEventsAndLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	tmp := t.TempDir()
	path := filepath.Join(tmp, "claude-conv-1.jsonl")
	// Meta / local-command wrapper lines must never leak into Chat.
	appendLine(t, path, `{"type":"user","uuid":"meta-1","sessionId":"claude-conv-1","cwd":"/repo","isMeta":true,"timestamp":"2026-11-27T00:00:00Z","message":{"role":"user","content":"<local-command-caveat>ignore</local-command-caveat>"}}`)

	reg := NewRegistry()
	ch, err := reg.Watch(ctx, "claude", WatchRequest{
		Handle: history.Handle{Provider: "claude", ConversationID: "claude-conv-1", Path: path, Cwd: "/repo", Resumable: true},
		Parser: history.ClaudeParser{},
	})
	if err != nil {
		t.Fatal(err)
	}

	appendLine(t, path, `{"type":"user","uuid":"u1","sessionId":"claude-conv-1","cwd":"/repo","timestamp":"2026-11-27T00:00:01Z","message":{"role":"user","content":"重构 chat 流式协议"}}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_USER
	})
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active
	})

	appendLine(t, path, `{"type":"assistant","uuid":"a1","sessionId":"claude-conv-1","cwd":"/repo","timestamp":"2026-11-27T00:00:02Z","message":{"role":"assistant","model":"claude-sonnet-4","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"Inspect remote.go"},{"type":"text","text":"我先查看 remote.go。"},{"type":"tool_use","id":"tu1","name":"Read","input":{"file_path":"remote.go"}}]}}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "a1"
	})
	// Intermediate assistant step with brief narration + tool_use must keep streaming draft active.
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active
	})

	// Claude Code persists tool_result blocks under JSONL type="user"; parser must emit ROLE_TOOL
	// so multi-step execution stays merged into one continuous Assistant turn.
	appendLine(t, path, `{"type":"user","uuid":"tr1","sessionId":"claude-conv-1","cwd":"/repo","timestamp":"2026-11-27T00:00:02Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu1","content":"package bridge\n"}]}}`)
	toolEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "tr1"
	})
	if toolEv.Message.Role != sidekickv1.Role_ROLE_TOOL {
		t.Fatalf("expected Claude tool_result record to emit ROLE_TOOL, got %v", toolEv.Message.Role)
	}

	appendLine(t, path, `{"type":"assistant","uuid":"a2","sessionId":"claude-conv-1","cwd":"/repo","timestamp":"2026-11-27T00:00:03Z","message":{"role":"assistant","model":"claude-sonnet-4","stop_reason":"end_turn","content":[{"type":"text","text":"已完成重构，不再抓取终端字符。"}]}}`)
	finalMsg := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "a2"
	})
	if finalMsg.Message.Parts[0].GetText().GetText() != "已完成重构，不再抓取终端字符。" {
		t.Fatalf("unexpected claude text: %+v", finalMsg.Message.Parts)
	}
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active
	})
}

func TestAntigravityAdapterStructuredEventsAndLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	tmp := t.TempDir()
	convID := "agy-conv-1"
	transcript := filepath.Join(tmp, "brain", convID, ".system_generated", "logs", "transcript.jsonl")
	_ = os.MkdirAll(filepath.Dir(transcript), 0o755)
	// Checkpoint & system metadata must be omitted from Chat.
	appendLine(t, transcript, `{"step_index":0,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-27T00:00:00Z","content":"internal checkpoint"}`)

	reg := NewRegistry()
	ch, err := reg.Watch(ctx, "agy", WatchRequest{
		Handle: history.Handle{Provider: "antigravity", ConversationID: convID, Path: transcript, Cwd: "/repo", Resumable: true},
		Parser: history.AntigravityParser{},
	})
	if err != nil {
		t.Fatal(err)
	}

	appendLine(t, transcript, `{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-27T00:00:01Z","content":"<USER_REQUEST>\n验证 agy 对话转译\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ts=1</ADDITIONAL_METADATA>"}`)
	uEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_USER
	})
	if uEv.Message.Parts[0].GetText().GetText() != "验证 agy 对话转译" {
		t.Fatalf("unexpected agy user prompt: %q", uEv.Message.Parts[0].GetText().GetText())
	}

	appendLine(t, transcript, `{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","created_at":"2026-11-27T00:00:02Z","model":"gemini-3-pro","thinking":"Checking files","tool_calls":[{"name":"read_file","args":{"Path":"/repo/main.go"}}]}`)
	dEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && strings.Contains(e.Draft.Status, "read_file")
	})
	if dEv.Draft.Model != "gemini-3-pro" {
		t.Fatalf("unexpected agy draft model: %+v", dEv.Draft)
	}

	appendLine(t, transcript, `{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-27T00:00:02.500Z","content":"package main"}`)
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Status == "思考下一步…"
	})

	appendLine(t, transcript, `{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-27T00:00:03Z","model":"gemini-3-pro","content":"agy 结构化转译正常。"}`)
	aEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "step-4"
	})
	if aEv.Message.Parts[0].GetText().GetText() != "agy 结构化转译正常。" {
		t.Fatalf("unexpected agy reply: %+v", aEv.Message.Parts)
	}
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active
	})
}

func TestDevinAdapterStructuredEventsAndLifecycle(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 6*time.Second)
	defer cancel()

	tmp := t.TempDir()
	dbPath := filepath.Join(tmp, "sessions.db")
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()

	_, err = db.Exec(`
		CREATE TABLE sessions (
			id TEXT PRIMARY KEY,
			working_directory TEXT,
			model TEXT,
			created_at INTEGER,
			last_activity_at INTEGER,
			title TEXT,
			main_chain_id INTEGER,
			hidden INTEGER DEFAULT 0
		);
		CREATE TABLE message_nodes (
			row_id INTEGER PRIMARY KEY AUTOINCREMENT,
			session_id TEXT,
			node_id INTEGER,
			parent_node_id INTEGER,
			chat_message TEXT,
			created_at INTEGER
		);
	`)
	if err != nil {
		t.Fatal(err)
	}

	sysMsg, _ := json.Marshal(map[string]any{"message_id": "d-sys", "role": "system", "content": "System rules"})
	_, err = db.Exec(`INSERT INTO sessions (id, working_directory, model, created_at, last_activity_at, title, main_chain_id) VALUES ('devin-1', '/repo', 'devin-swe', 1000, 1000, 'Devin Test', 1)`)
	if err != nil {
		t.Fatal(err)
	}
	_, err = db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES ('devin-1', 1, NULL, ?, 1000)`, string(sysMsg))
	if err != nil {
		t.Fatal(err)
	}

	reg := NewRegistry()
	ch, err := reg.Watch(ctx, "devin", WatchRequest{
		Handle: history.Handle{Provider: "devin", ConversationID: "devin-1", Path: dbPath, Cwd: "/repo", Resumable: true},
		Parser: history.DevinParser{},
	})
	if err != nil {
		t.Fatal(err)
	}

	// Insert user turn + tool call + tool result + final assistant answer into Devin SQLite DB.
	userMsg, _ := json.Marshal(map[string]any{"message_id": "d-u1", "role": "user", "content": "修复 devin 同步"})
	toolCallMsg, _ := json.Marshal(map[string]any{
		"message_id": "d-a1",
		"role":       "assistant",
		"thinking":   "先运行单测",
		"tool_calls": []map[string]any{{"id": "tc1", "name": "bash", "arguments": map[string]any{"command": "go test ./..."}}},
	})
	toolResMsg, _ := json.Marshal(map[string]any{"message_id": "d-t1", "role": "tool", "tool_call_id": "tc1", "content": "PASS"})
	finalAsst, _ := json.Marshal(map[string]any{"message_id": "d-a2", "role": "assistant", "content": "Devin 修复完成并通过全部测试。"})

	_, err = db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES ('devin-1', 2, 1, ?, 1001)`, string(userMsg))
	if err != nil {
		t.Fatal(err)
	}
	_, err = db.Exec(`UPDATE sessions SET main_chain_id = 2, last_activity_at = 1001 WHERE id = 'devin-1'`)
	if err != nil {
		t.Fatal(err)
	}

	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "d-u1" && e.Message.Role == sidekickv1.Role_ROLE_USER
	})
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active
	})

	_, _ = db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES ('devin-1', 3, 2, ?, 1002)`, string(toolCallMsg))
	_, _ = db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES ('devin-1', 4, 3, ?, 1003)`, string(toolResMsg))
	_, _ = db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES ('devin-1', 5, 4, ?, 1004)`, string(finalAsst))
	_, _ = db.Exec(`UPDATE sessions SET main_chain_id = 5, last_activity_at = 1004 WHERE id = 'devin-1'`)

	finalEv := waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "d-a2"
	})
	if !strings.Contains(finalEv.Message.Parts[0].GetText().GetText(), "Devin 修复完成") {
		t.Fatalf("unexpected devin final text: %+v", finalEv.Message.Parts)
	}
	_ = waitForEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active
	})
}
