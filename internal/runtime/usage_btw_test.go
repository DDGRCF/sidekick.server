package runtime

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestCodexUsageQuotaCompactAndBtw(t *testing.T) {
	dir := t.TempDir()
	fakeCodex := filepath.Join(dir, "fake_codex.py")
	script := `#!/usr/bin/env python3
import sys, json

if len(sys.argv) > 1 and sys.argv[1] == "exec":
    prompt = sys.stdin.read()
    assert "Side question:" in prompt, prompt
    assert "为什么选 SQLite" in prompt, prompt
    print("因为 SQLite 零运维且纯 Go 可嵌。")
    sys.exit(0)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method", "")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"serverInfo":{"name":"codex"}}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"data":[{"id":"gpt-5.4","displayName":"GPT-5.4","isDefault":True,"supportedReasoningEfforts":[{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"thread":{"id":"th-u1"},"model":"gpt-5.4","reasoningEffort":"medium"}}), flush=True)
    elif m == "account/rateLimits/read":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"rateLimits":{"planType":"plus","primary":{"usedPercent":38,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":61,"windowDurationMins":10080,"resetsAt":1800500000}}}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"turn":{"id":"turn-1"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":"th-u1","turnId":"turn-1","tokenUsage":{"modelContextWindow":200000,"last":{"inputTokens":60000,"cachedInputTokens":20000,"cacheWriteInputTokens":0,"outputTokens":4000,"reasoningOutputTokens":1000,"totalTokens":84000},"total":{"inputTokens":60000,"cachedInputTokens":20000,"cacheWriteInputTokens":0,"outputTokens":4000,"reasoningOutputTokens":1000,"totalTokens":84000}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"id":"m1","type":"agentMessage","text":"已使用 SQLite。"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}), flush=True)
    elif m == "thread/compact/start":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"thread/compacted","params":{"threadId":"th-u1","turnId":"turn-c"}}), flush=True)
`
	if err := os.WriteFile(fakeCodex, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeCodex}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "codex", dir, "", "u0000001")
	if err != nil {
		t.Fatalf("start codex: %v", err)
	}
	defer func() { _ = sess.Close() }()

	// Trigger on-demand RefreshUsage (as GetSessionConfig does) to populate quota.
	if refresher, ok := sess.(UsageRefresher); ok {
		refresher.RefreshUsage(context.Background())
	}
	q := sess.Config().GetQuota()
	if q == nil || q.GetPlan() != "plus" || len(q.GetWindows()) != 2 {
		t.Fatalf("expected codex quota with 2 windows, got %+v", q)
	}
	if q.GetWindows()[0].GetLabel() != "5h" || q.GetWindows()[0].GetUsedPercent() != 38 {
		t.Fatalf("unexpected primary window: %+v", q.GetWindows()[0])
	}
	if quotas := mgr.ToolQuotas(); quotas["codex"] == nil || quotas["codex"].GetPlan() != "plus" {
		t.Fatalf("expected manager ToolQuotas codex cache, got %+v", quotas)
	}

	// Send a normal turn to trigger thread/tokenUsage/updated.
	if err := sess.SendPrompt(context.Background(), "检查数据库"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if u := sess.Config().GetContextUsage(); u != nil && u.GetPercent() == 42 {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 84000 || cu.GetMaxTokens() != 200000 || cu.GetPercent() != 42 {
		t.Fatalf("unexpected codex context usage: %+v", cu)
	}

	// The usage event can land before the turn-end is processed; /compact is only
	// accepted while idle, so wait for the turn to finish first.
	deadline = time.Now().Add(3 * time.Second)
	for sess.Config().GetIsRunning() && time.Now().Before(deadline) {
		time.Sleep(25 * time.Millisecond)
	}
	if sess.Config().GetIsRunning() {
		t.Fatal("codex turn still running before /compact")
	}

	// Test native /compact via thread/compact/start -> ROLE_SYSTEM SystemEventPart (no fake user/assistant bubbles).
	if err := sess.SendPrompt(context.Background(), "/compact"); err != nil {
		t.Fatalf("/compact: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	foundCompact := false
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() == sidekickv1.Role_ROLE_USER && len(m.GetParts()) > 0 &&
				strings.HasPrefix(m.GetParts()[0].GetText().GetText(), "/compact") {
				t.Fatalf("unexpected user /compact message in transcript: %+v", m)
			}
			if m.GetRole() == sidekickv1.Role_ROLE_SYSTEM && len(m.GetParts()) > 0 {
				if se := m.GetParts()[0].GetSystemEvent(); se != nil &&
					se.GetKind() == "compact_completed" &&
					se.GetTitle() == "上下文已压缩" {
					if strings.Contains(se.GetDetail(), "关键状态已保留") {
						t.Fatalf("compact detail must not claim key state was retained: %q", se.GetDetail())
					}
					foundCompact = true
					break
				}
			}
		}
		if foundCompact {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !foundCompact {
		t.Fatalf("expected /compact SystemEventPart completion message")
	}

	// Test out-of-band /btw via ephemeral codex exec.
	if err := sess.SendPrompt(context.Background(), "/btw 为什么选 SQLite"); err != nil {
		t.Fatalf("/btw: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	foundBtw := false
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() == sidekickv1.Role_ROLE_ASSISTANT && len(m.GetParts()) > 0 {
				txt := m.GetParts()[0].GetText().GetText()
				if strings.HasPrefix(txt, "> **[旁白 /btw]** 为什么选 SQLite") && strings.Contains(txt, "零运维") {
					foundBtw = true
					break
				}
			}
		}
		if foundBtw {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !foundBtw {
		t.Fatalf("expected formatted /btw reply")
	}
}

func TestClaudeUsageQuotaAndBtw(t *testing.T) {
	dir := t.TempDir()
	fakeClaude := filepath.Join(dir, "fake_claude.py")
	script := `#!/usr/bin/env python3
import sys, json

if "--no-session-persistence" in sys.argv:
    prompt = sys.stdin.read()
    assert "解释一下缓存" in prompt, prompt
    print("缓存命中可以显著减少首字延迟。")
    sys.exit(0)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    ev = json.loads(line)
    t = ev.get("type")
    if t == "control_request":
        rid = ev.get("request_id")
        print(json.dumps({"type":"control_response","response":{"request_id":rid,"subtype":"success","response":{"models":[{"value":"claude-sonnet-4-5","displayName":"Claude Sonnet 4.5"}]}}}), flush=True)
    elif t == "user":
        print(json.dumps({"type":"assistant","uuid":"a1","session_id":"cl-u1","message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"已完成分析。"}],"usage":{"input_tokens":10000,"cache_read_input_tokens":40000,"cache_creation_input_tokens":5000,"output_tokens":5000}}}), flush=True)
        print(json.dumps({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.44,"resetsAt":1800001234}}), flush=True)
        print(json.dumps({"type":"result","uuid":"r1","session_id":"cl-u1","is_error":False,"total_cost_usd":0.27,"modelUsage":{"claude-sonnet-4-5":{"inputTokens":10000,"outputTokens":5000,"cacheReadInputTokens":40000,"cacheCreationInputTokens":5000,"contextWindow":200000,"costUSD":0.27}}}), flush=True)
`
	if err := os.WriteFile(fakeClaude, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeClaude}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "claude", dir, "", "c0000001")
	if err != nil {
		t.Fatalf("start claude: %v", err)
	}
	defer func() { _ = sess.Close() }()

	if err := sess.SendPrompt(context.Background(), "分析缓存策略"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		cfg := sess.Config()
		if cfg.GetContextUsage().GetHasCost() && cfg.GetQuota() != nil && len(cfg.GetQuota().GetWindows()) == 1 {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 60000 || cu.GetMaxTokens() != 200000 || cu.GetPercent() != 30 || !cu.GetHasCost() || cu.GetCostUsd() < 0.26 {
		t.Fatalf("unexpected claude context usage: %+v", cu)
	}
	q := sess.Config().GetQuota()
	if q == nil || len(q.GetWindows()) != 1 || q.GetWindows()[0].GetLabel() != "5h" || q.GetWindows()[0].GetUsedPercent() != 44 {
		t.Fatalf("unexpected claude quota: %+v", q)
	}

	if err := sess.SendPrompt(context.Background(), "/btw 解释一下缓存"); err != nil {
		t.Fatalf("/btw: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	foundBtw := false
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() == sidekickv1.Role_ROLE_ASSISTANT && len(m.GetParts()) > 0 {
				txt := m.GetParts()[0].GetText().GetText()
				if strings.HasPrefix(txt, "> **[旁白 /btw]** 解释一下缓存") && strings.Contains(txt, "首字延迟") {
					foundBtw = true
					break
				}
			}
		}
		if foundBtw {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !foundBtw {
		t.Fatalf("expected formatted claude /btw reply")
	}
}

func TestPiSessionStatsContextUsage(t *testing.T) {
	dir := t.TempDir()
	fakePi := filepath.Join(dir, "fake_pi.py")
	script := `#!/usr/bin/env python3
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    t = req.get("type")
    if t == "get_available_models":
        print(json.dumps({"type":"response","id":rid,"command":"get_available_models","success":True,"data":{"models":[{"id":"m1","provider":"p","name":"M1","reasoning":True,"contextWindow":200000}]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":rid,"command":"get_state","success":True,"data":{"model":{"id":"m1","provider":"p","name":"M1","reasoning":True,"contextWindow":200000},"thinkingLevel":"high","isStreaming":False,"sessionId":"pi-u1"}}), flush=True)
    elif t == "get_session_stats":
        print(json.dumps({"type":"response","id":rid,"command":"get_session_stats","success":True,"data":{"tokens":{"input":50000,"output":10000,"cacheRead":20000,"cacheWrite":5000,"total":85000},"cost":0.45,"contextUsage":{"tokens":70000,"contextWindow":200000,"percent":35}}}), flush=True)
`
	if err := os.WriteFile(fakePi, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakePi}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "pi", dir, "", "p0000001")
	if err != nil {
		t.Fatalf("start pi: %v", err)
	}
	defer func() { _ = sess.Close() }()

	if refresher, ok := sess.(UsageRefresher); ok {
		refresher.RefreshUsage(context.Background())
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 70000 || cu.GetMaxTokens() != 200000 || cu.GetPercent() != 35 || !cu.GetHasCost() || cu.GetCostUsd() < 0.44 {
		t.Fatalf("unexpected pi context usage: %+v", cu)
	}
}

func TestParseAntigravityUsageJSON(t *testing.T) {
	sample := []byte(`{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.934,"reset_time":"2026-12-13T01:42:54Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.787,"reset_time":"2026-12-06T06:42:54Z"}]},{"name":"Claude and GPT models","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.6,"reset_time":"2026-12-06T08:00:00Z"}]}]}}}`)

	qGemini := parseAntigravityUsageJSON(sample, "gemini-4-neon-high", 1700000000000)
	if qGemini == nil || len(qGemini.GetWindows()) != 4 {
		t.Fatalf("expected 4 windows, got %+v", qGemini)
	}
	if w0 := qGemini.GetWindows()[0]; w0.GetLabel() != "Gemini 5h" || w0.GetUsedPercent() != 21 || w0.GetResetsAtUnixSec() <= 0 {
		t.Fatalf("unexpected first gemini window: %+v", w0)
	}
	if w1 := qGemini.GetWindows()[1]; w1.GetLabel() != "Gemini 7d" || w1.GetUsedPercent() != 7 {
		t.Fatalf("unexpected second gemini window: %+v", w1)
	}
	if w3 := qGemini.GetWindows()[3]; w3.GetLabel() != "Claude/GPT 7d" || w3.GetResetsAtUnixSec() != 0 {
		t.Fatalf("expected epoch reset time to normalize to 0, got %+v", w3)
	}

	qClaude := parseAntigravityUsageJSON(sample, "claude-opus-5-5-high", 1700000000000)
	if qClaude == nil || qClaude.GetWindows()[0].GetLabel() != "Claude/GPT 5h" || qClaude.GetWindows()[0].GetUsedPercent() != 40 {
		t.Fatalf("expected Claude/GPT 5h first for claude model, got %+v", qClaude.GetWindows()[0])
	}
}

func TestAntigravityACPUsageAndQuota(t *testing.T) {
	dir := t.TempDir()
	fakeAgy := filepath.Join(dir, "fake_agy.py")
	script := `#!/usr/bin/env python3
import sys, json

if len(sys.argv) > 1 and sys.argv[1] == "usage":
    print(json.dumps({"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9,"reset_time":"2026-12-13T01:42:54Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-06T06:42:54Z"}]}]}}}))
    sys.exit(0)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method", "")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-s1","models":{"currentModelId":"gemini-4-neon-high"}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-s1","models":{"currentModelId":"gemini-4-neon-high","availableModels":[{"modelId":"gemini-4-neon-high","name":"Gemini 4 Neon (High)"}]}}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-s1","update":{"sessionUpdate":"usage_update","used":209715,"size":1048576}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","usage":{"inputTokens":200000,"outputTokens":9715,"cachedReadTokens":50000,"cachedWriteTokens":0,"totalTokens":209715}}}), flush=True)
`
	if err := os.WriteFile(fakeAgy, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeAgy}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "antigravity", dir, "", "a0000001")
	if err != nil {
		t.Fatalf("start antigravity: %v", err)
	}
	defer func() { _ = sess.Close() }()

	if refresher, ok := sess.(UsageRefresher); ok {
		refresher.RefreshUsage(context.Background())
	}
	q := sess.Config().GetQuota()
	if q == nil || len(q.GetWindows()) != 2 || q.GetWindows()[0].GetLabel() != "Gemini 5h" || q.GetWindows()[0].GetUsedPercent() != 25 {
		t.Fatalf("unexpected antigravity quota: %+v", q)
	}

	if err := sess.SendPrompt(context.Background(), "hi"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if u := sess.Config().GetContextUsage(); u != nil && u.GetPercent() == 20 && u.GetInputTokens() == 200000 {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 209715 || cu.GetMaxTokens() != 1048576 || cu.GetPercent() != 20 || cu.GetCacheReadTokens() != 50000 {
		t.Fatalf("unexpected antigravity context usage: %+v", cu)
	}
}

func TestExecuteBtwSupportsAllToolsQuoteAndHistory(t *testing.T) {
	dir := t.TempDir()
	fakeCli := filepath.Join(dir, "fake_btw.py")
	script := `#!/usr/bin/env python3
import sys, json

positional_tools = {"pi", "devin"}
tool = sys.argv[1]
args = sys.argv[2:]
if tool in positional_tools:
    prompt = args[-1]
else:
    prompt = sys.stdin.read()

print(json.dumps({"tool": tool, "args": args, "prompt": prompt}, ensure_ascii=False))
`
	if err := os.WriteFile(fakeCli, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, toolKey, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		toolName := strings.TrimSuffix(toolKey, "-btw")
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeCli, toolName}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	longChinese := strings.Repeat("中文上下文片段。", 6000) // > 40KB
	msgs := []*sidekickv1.Message{
		{
			Seq:  1,
			Role: sidekickv1.Role_ROLE_SYSTEM,
			Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_SystemEvent{SystemEvent: &sidekickv1.SystemEventPart{
				Kind:  "compact_completed",
				Title: "上下文已压缩",
			}}}},
		},
		{
			Seq:   2,
			Role:  sidekickv1.Role_ROLE_USER,
			Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: longChinese}}}},
		},
		{
			Seq:   3,
			Role:  sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "这是最近一条主回复"}}}},
		},
	}

	for _, tc := range []string{"pi", "claude", "codex", "antigravity", "omp", "grok", "devin"} {
		ans, err := mgr.ExecuteBtw(context.Background(), BtwInput{
			Tool:         tc,
			Model:        "test-model",
			Cwd:          dir,
			Messages:     msgs,
			QuoteAuthor:  "claude-sonnet",
			QuoteExcerpt: "关键限流逻辑在这里",
			History: []BtwTurn{
				{Role: "user", Text: "上一轮旁白问题"},
				{Role: "assistant", Text: "上一轮旁白回答"},
			},
			Question: "这会阻塞主流程吗？",
		})
		if err != nil {
			t.Fatalf("ExecuteBtw(%s) error: %v", tc, err)
		}
		if !strings.Contains(ans, `"tool": "`+tc+`"`) {
			t.Fatalf("unexpected tool output for %s: %s", tc, ans)
		}
		if !strings.Contains(ans, "Quoted excerpt (from claude-sonnet):") ||
			!strings.Contains(ans, "关键限流逻辑在这里") ||
			!strings.Contains(ans, "Previous side-thread turns:") ||
			!strings.Contains(ans, "上一轮旁白问题") ||
			!strings.Contains(ans, "Side question:") ||
			!strings.Contains(ans, "这会阻塞主流程吗？") {
			t.Fatalf("prompt for %s missing expected sections: %s", tc, ans)
		}
		if strings.Contains(ans, "上下文已压缩") {
			t.Fatalf("expected SystemEventPart to be omitted from btw context")
		}
		if !utf8.ValidString(ans) {
			t.Fatalf("expected valid UTF-8 after truncation for %s", tc)
		}
		if tc == "pi" {
			for _, flag := range []string{"--no-session", "--no-tools", "--no-extensions", "--model", "test-model"} {
				if !strings.Contains(ans, flag) {
					t.Fatalf("expected pi btw args to contain %s, got %s", flag, ans)
				}
			}
		}
	}
}

func TestPiCompactEmitsSystemEvent(t *testing.T) {
	dir := t.TempDir()
	fakePi := filepath.Join(dir, "fake_pi_compact.py")
	script := `#!/usr/bin/env python3
import sys, json

compacted = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    t = req.get("type")
    if t == "get_available_models":
        print(json.dumps({"type":"response","id":rid,"command":t,"success":True,"data":{"models":[{"id":"m1","provider":"p","name":"M1","reasoning":True,"contextWindow":200000}]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":rid,"command":t,"success":True,"data":{"model":{"id":"m1","provider":"p","name":"M1","reasoning":True,"contextWindow":200000},"thinkingLevel":"high","isStreaming":False,"sessionId":"pi-c1"}}), flush=True)
    elif t == "get_session_stats":
        tok = 18000 if compacted else 84000
        print(json.dumps({"type":"response","id":rid,"command":t,"success":True,"data":{"tokens":{"input":tok,"output":0,"cacheRead":0,"cacheWrite":0,"total":tok},"contextUsage":{"tokens":tok,"contextWindow":200000,"percent":int(tok*100/200000)}}}), flush=True)
    elif t == "compact":
        compacted = True
        assert req.get("customInstructions") == "保留接口改动", req
        print(json.dumps({"type":"response","command":"compact","success":True,"data":{"tokensBefore":84000}}), flush=True)
`
	if err := os.WriteFile(fakePi, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakePi}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "pi", dir, "", "pc000001")
	if err != nil {
		t.Fatalf("start pi: %v", err)
	}
	defer func() { _ = sess.Close() }()

	if err := sess.Compact(context.Background(), "保留接口改动"); err != nil {
		t.Fatalf("Compact: %v", err)
	}

	deadline := time.Now().Add(4 * time.Second)
	var completed *sidekickv1.SystemEventPart
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() != sidekickv1.Role_ROLE_SYSTEM && m.GetRole() != sidekickv1.Role_ROLE_UNSPECIFIED {
				t.Fatalf("unexpected non-system message during compact: %+v", m)
			}
			if len(m.GetParts()) > 0 {
				if se := m.GetParts()[0].GetSystemEvent(); se != nil && se.GetKind() == "compact_completed" {
					completed = se
					break
				}
			}
		}
		if completed != nil && !sess.Config().GetIsRunning() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if completed == nil {
		t.Fatalf("expected compact_completed system event")
	}
	if !strings.Contains(completed.GetDetail(), "84k → 18k") {
		t.Fatalf("expected token before/after delta in detail, got %q", completed.GetDetail())
	}
}

func TestClaudeAndACPCompactEmitSystemEvent(t *testing.T) {
	dir := t.TempDir()
	fakeClaude := filepath.Join(dir, "fake_claude_compact.py")
	claudeScript := `#!/usr/bin/env python3
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    ev = json.loads(line)
    t = ev.get("type")
    if t == "control_request":
        rid = ev.get("request_id")
        print(json.dumps({"type":"control_response","response":{"request_id":rid,"subtype":"success","response":{"models":[{"value":"claude-sonnet-4-5","displayName":"Claude Sonnet 4.5"}]}}}), flush=True)
    elif t == "user":
        content = ev.get("message", {}).get("content", "")
        if content == "/compact fail":
            print(json.dumps({"type":"result","uuid":"r2","session_id":"cl-c1","is_error":True,"result":"nothing to compact"}), flush=True)
        else:
            print(json.dumps({"type":"system","subtype":"compact_boundary","session_id":"cl-c1","compact_metadata":{"pre_tokens":90000}}), flush=True)
            print(json.dumps({"type":"result","uuid":"r1","session_id":"cl-c1","is_error":False,"modelUsage":{"claude-sonnet-4-5":{"inputTokens":12000,"outputTokens":2000,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"contextWindow":200000}}}), flush=True)
`
	if err := os.WriteFile(fakeClaude, []byte(claudeScript), 0o755); err != nil {
		t.Fatal(err)
	}

	fakeAgy := filepath.Join(dir, "fake_agy_compact.py")
	agyScript := `#!/usr/bin/env python3
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method", "")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-c1","models":{"currentModelId":"gemini-4-neon-high"}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-c1","models":{"currentModelId":"gemini-4-neon-high","availableModels":[{"modelId":"gemini-4-neon-high","name":"Gemini 4 Neon (High)"}]}}}), flush=True)
    elif m == "session/prompt":
        txt = req.get("prompt", [{}])[0].get("text", "")
        if txt == "/compact fail":
            print(json.dumps({"jsonrpc":"2.0","id":rid,"error":{"code":-32000,"message":"compact unsupported"}}), flush=True)
        else:
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-c1","update":{"sessionUpdate":"usage_update","used":22000,"size":1048576}}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}), flush=True)
`
	if err := os.WriteFile(fakeAgy, []byte(agyScript), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, tool, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		script := fakeClaude
		if tool == "antigravity" {
			script = fakeAgy
		}
		cmd := exec.CommandContext(ctx, "python3", append([]string{script}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	cs, err := mgr.Start(context.Background(), "claude", dir, "", "cc000001")
	if err != nil {
		t.Fatalf("start claude: %v", err)
	}
	defer func() { _ = cs.Close() }()

	if err := cs.Compact(context.Background(), ""); err != nil {
		t.Fatalf("claude Compact: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	var claudeEvent *sidekickv1.SystemEventPart
	for time.Now().Before(deadline) {
		for _, m := range cs.Messages(0, 20) {
			if m.GetRole() == sidekickv1.Role_ROLE_SYSTEM && len(m.GetParts()) > 0 {
				if se := m.GetParts()[0].GetSystemEvent(); se != nil && se.GetKind() == "compact_completed" {
					claudeEvent = se
				}
			}
		}
		if claudeEvent != nil && !cs.Config().GetIsRunning() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if claudeEvent == nil || claudeEvent.GetTitle() != "上下文已压缩" {
		t.Fatalf("expected claude compact_completed event, got %+v", claudeEvent)
	}

	if err := cs.Compact(context.Background(), "fail"); err != nil {
		t.Fatalf("claude Compact fail: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	var claudeErr *sidekickv1.SystemEventPart
	for time.Now().Before(deadline) {
		for _, m := range cs.Messages(0, 20) {
			if m.GetRole() == sidekickv1.Role_ROLE_SYSTEM && len(m.GetParts()) > 0 {
				if se := m.GetParts()[0].GetSystemEvent(); se != nil && se.GetKind() == "compact_failed" {
					claudeErr = se
				}
			}
		}
		if claudeErr != nil && !cs.Config().GetIsRunning() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if claudeErr == nil || !claudeErr.GetIsError() || !strings.Contains(claudeErr.GetDetail(), "nothing to compact") {
		t.Fatalf("expected claude compact_failed event, got %+v", claudeErr)
	}

	as, err := mgr.Start(context.Background(), "antigravity", dir, "", "ac000001")
	if err != nil {
		t.Fatalf("start agy: %v", err)
	}
	defer func() { _ = as.Close() }()

	if err := as.Compact(context.Background(), ""); err != nil {
		t.Fatalf("agy Compact: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	var agyEvent *sidekickv1.SystemEventPart
	for time.Now().Before(deadline) {
		msgs := as.Messages(0, 20)
		for _, m := range msgs {
			if m.GetRole() != sidekickv1.Role_ROLE_SYSTEM {
				t.Fatalf("unexpected non-system message in agy compact transcript: %+v", m)
			}
			if len(m.GetParts()) > 0 {
				if se := m.GetParts()[0].GetSystemEvent(); se != nil && se.GetKind() == "compact_completed" {
					agyEvent = se
				}
			}
		}
		if agyEvent != nil && !as.Config().GetIsRunning() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if agyEvent == nil {
		t.Fatalf("expected agy compact_completed event")
	}
}

func TestSessionBaseBeginCompactRejectsOverlapAndSettlesOnClose(t *testing.T) {
	b := newSessionBase(StartSpec{
		SID:          "acp-test",
		Tool:         "antigravity",
		Cwd:          "/tmp",
		ResumeConvID: "conv-1",
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO)

	seq, cid, err := b.beginCompact("test-model", "keep plan")
	if err != nil {
		t.Fatalf("first beginCompact unexpected err: %v", err)
	}
	if seq == 0 || cid == "" {
		t.Fatalf("expected non-zero seq and cid, got seq=%d cid=%q", seq, cid)
	}

	// Second concurrent compact must be rejected atomically without appending another message.
	if _, _, err := b.beginCompact("test-model", "dup"); !errors.Is(err, ErrCompactBusy) {
		t.Fatalf("expected ErrCompactBusy on overlapping compact, got %v", err)
	}
	if msgs := b.Messages(0, 10); len(msgs) != 1 {
		t.Fatalf("expected exactly 1 system message, got %d", len(msgs))
	}

	// Closing mid-compact must settle compact_started into compact_failed so clients never hang.
	b.markClosed("process exited")
	msgs := b.Messages(0, 10)
	if len(msgs) != 1 || len(msgs[0].GetParts()) == 0 {
		t.Fatalf("expected settled system event message, got %+v", msgs)
	}
	se := msgs[0].GetParts()[0].GetSystemEvent()
	if se == nil || se.GetKind() != "compact_failed" || !se.GetIsError() {
		t.Fatalf("expected compact_failed after markClosed, got %+v", se)
	}
}

func TestACPConfigOptionUpdateUnwrapsUpdateAndClearsUnsupportedThinking(t *testing.T) {
	b := newSessionBase(StartSpec{
		SID:  "acp-opt",
		Tool: "antigravity",
		Cwd:  "/tmp",
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO)
	s := &acpRPCSession{
		sessionBase: b,
		sessionID:   "conv-opt",
	}

	// Simulate initial session/new setup with thought_level options.
	s.applySessionSetupResult("conv-opt", []byte(`{
		"sessionId":"conv-opt",
		"configOptions":[
			{"id":"model","category":"model","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"gemini-pro-orchestrator","name":"Orchestrator"}]},
			{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}
		]
	}`))
	cfg := s.Config()
	if cfg.GetModel() != "gemini-4-neon" || cfg.GetThinkingLevel() != "high" || !reflect.DeepEqual(cfg.GetAvailableThinkingLevels(), []string{"low", "high", "xhigh"}) {
		t.Fatalf("unexpected initial cfg: %+v", cfg)
	}

	// Unwrap {"update": {"sessionUpdate": "config_option_update", ...}} and clear thinking when switching to a model without thought_level.
	s.handleSessionUpdate([]byte(`{
		"sessionId":"conv-opt",
		"update":{
			"sessionUpdate":"config_option_update",
			"configOptions":[
				{"id":"model","category":"model","currentValue":"gemini-pro-orchestrator","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"gemini-pro-orchestrator","name":"Orchestrator"}]}
			]
		}
	}`))
	cfg = s.Config()
	if cfg.GetModel() != "gemini-pro-orchestrator" {
		t.Fatalf("expected model updated from config_option_update, got %q", cfg.GetModel())
	}
	if cfg.GetThinkingLevel() != "" || len(cfg.GetAvailableThinkingLevels()) != 0 {
		t.Fatalf("expected thinking cleared for orchestrator without thought_level, got level=%q levels=%v", cfg.GetThinkingLevel(), cfg.GetAvailableThinkingLevels())
	}
}

// Real agy session/new carries no model info (only modes + a mode option); the bridge
// must fall back to session/resume, whose result has the full models + configOptions.
func TestAntigravitySessionNewWithoutModelsFallsBackToResume(t *testing.T) {
	dir := t.TempDir()
	fakeAgy := filepath.Join(dir, "fake_agy_resume.py")
	script := `#!/usr/bin/env python3
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method", "")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-r1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"configOptions":[{"id":"mode","category":"mode","currentValue":"default","options":[{"value":"default","name":"Default"}]}]}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"agy-r1","models":{"currentModelId":"gemini-4-neon","availableModels":[{"modelId":"gemini-4-neon","name":"Gemini 4 Neon"},{"modelId":"claude-sonnet-5-5","name":"Claude Sonnet 5.5"}]},"configOptions":[{"id":"model","category":"model","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"claude-sonnet-5-5","name":"Claude Sonnet 5.5"}]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}), flush=True)
`
	if err := os.WriteFile(fakeAgy, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _ string, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeAgy}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})
	sess, err := mgr.Start(context.Background(), "antigravity", dir, "", "agr00001")
	if err != nil {
		t.Fatalf("start agy: %v", err)
	}
	defer func() { _ = sess.Close() }()

	cfg := sess.Config()
	deadline := time.Now().Add(3 * time.Second)
	for len(cfg.GetAvailableModels()) != 2 && time.Now().Before(deadline) {
		time.Sleep(25 * time.Millisecond)
		cfg = sess.Config()
	}
	if len(cfg.GetAvailableModels()) != 2 {
		t.Fatalf("expected 2 models from session/resume fallback, got %+v", cfg.GetAvailableModels())
	}
	if cfg.GetModel() != "gemini-4-neon" {
		t.Fatalf("expected current model gemini-4-neon, got %q", cfg.GetModel())
	}
	current := 0
	for _, m := range cfg.GetAvailableModels() {
		if m.GetCurrent() {
			current++
		}
	}
	if current != 1 {
		t.Fatalf("expected exactly 1 current model, got %d", current)
	}
}

func TestACPSetConfigAppliesResultConfigOptions(t *testing.T) {
	dir := t.TempDir()
	fakeAgy := filepath.Join(dir, "fake_agy_cfg.py")
	script := `#!/usr/bin/env python3
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    m = req.get("method", "")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({
            "jsonrpc":"2.0","id":rid,
            "result":{
                "sessionId":"agy-cfg-1",
                "configOptions":[
                    {"id":"model","category":"model","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"}]},
                    {"id":"thought_level","category":"thought_level","currentValue":"xhigh","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"},{"value":"xhigh","name":"Extra"}]}
                ]
            }
        }), flush=True)
    elif m == "session/set_config_option":
        p = req.get("params", {})
        val = p.get("value")
        # Switching to gemini-4-carbon narrows available thinking levels and clamps xhigh -> high.
        print(json.dumps({
            "jsonrpc":"2.0","id":rid,
            "result":{
                "configOptions":[
                    {"id":"model","category":"model","currentValue":val if p.get("configId")=="model" else "gemini-4-carbon","options":[{"value":"gemini-4-neon","name":"Gemini 4 Neon"},{"value":"gemini-4-carbon","name":"Gemini 4 Carbon"}]},
                    {"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}
                ]
            }
        }), flush=True)
`
	if err := os.WriteFile(fakeAgy, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _ string, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeAgy}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})
	sess, err := mgr.Start(context.Background(), "antigravity", dir, "", "agcfg01")
	if err != nil {
		t.Fatalf("start agy: %v", err)
	}
	defer func() { _ = sess.Close() }()

	updated, err := sess.SetConfig(context.Background(), &sidekickv1.SetSessionConfigRequest{
		Model: "gemini-4-carbon",
	})
	if err != nil {
		t.Fatalf("SetConfig: %v", err)
	}
	if updated.GetModel() != "gemini-4-carbon" || updated.GetThinkingLevel() != "high" {
		t.Fatalf("expected carbon/high from set_config_option result, got model=%q thinking=%q", updated.GetModel(), updated.GetThinkingLevel())
	}
	if !reflect.DeepEqual(updated.GetAvailableThinkingLevels(), []string{"low", "medium", "high"}) {
		t.Fatalf("expected narrowed thinking levels [low medium high], got %v", updated.GetAvailableThinkingLevels())
	}
}

func TestReadAntigravityTranscriptSnapshot(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "transcript.jsonl")
	content := strings.Join([]string{
		`{"type":"USER_INPUT","step_index":1,"content":"hello"}`,
		`{"type":"PLANNER_RESPONSE","step_index":2,"model":"gemini-4-neon-high","input_tokens":7000,"output_tokens":500,"cache_read_tokens":113000}`,
		`{"type":"GENERIC","step_index":3,"content":"done"}`,
	}, "\n")
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	model, thinking, cu := readAntigravityTranscriptSnapshotFromPath(path)
	if model != "gemini-4-neon" || thinking != "high" {
		t.Fatalf("expected gemini-4-neon/high, got %q/%q", model, thinking)
	}
	if cu == nil || cu.GetUsedTokens() != 120000 || cu.GetMaxTokens() != 1000000 || cu.GetPercent() != 12 {
		t.Fatalf("unexpected context usage: %+v", cu)
	}
}

func TestReadCodexAndClaudeTranscriptSnapshot(t *testing.T) {
	dir := t.TempDir()

	codexPath := filepath.Join(dir, "codex.jsonl")
	codexLines := strings.Join([]string{
		`{"type":"turn_context","payload":{"model":"gpt-6.1-terra","effort":"high"}}`,
		`{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":258400,"last_token_usage":{"input_tokens":45604,"cached_input_tokens":43776,"output_tokens":494,"total_tokens":46098}}}}`,
	}, "\n")
	if err := os.WriteFile(codexPath, []byte(codexLines), 0o600); err != nil {
		t.Fatal(err)
	}
	cm, ct, ccu := ReadTranscriptSnapshotByPath("codex", codexPath)
	if cm != "gpt-6.1-terra" || ct != "high" {
		t.Fatalf("expected codex gpt-6.1-terra/high, got %q/%q", cm, ct)
	}
	if ccu == nil || ccu.GetUsedTokens() != 46098 || ccu.GetMaxTokens() != 258400 || ccu.GetPercent() != 18 {
		t.Fatalf("unexpected codex context usage: %+v", ccu)
	}

	claudePath := filepath.Join(dir, "claude.jsonl")
	claudeLines := strings.Join([]string{
		`{"type":"assistant","message":{"model":"claude-opus-5-5","usage":{"input_tokens":1000,"cache_read_input_tokens":39000,"cache_creation_input_tokens":0,"output_tokens":200}}}`,
		`{"type":"assistant","message":{"model":"<synthetic>","usage":{"input_tokens":0}}}`,
	}, "\n")
	if err := os.WriteFile(claudePath, []byte(claudeLines), 0o600); err != nil {
		t.Fatal(err)
	}
	clm, clt, clcu := ReadTranscriptSnapshotByPath("claude", claudePath)
	if clm != "claude-opus-5-5" || clt != "" {
		t.Fatalf("expected claude-opus-5-5/'', got %q/%q", clm, clt)
	}
	if clcu == nil || clcu.GetUsedTokens() != 40000 || clcu.GetMaxTokens() != 200000 || clcu.GetPercent() != 20 {
		t.Fatalf("unexpected claude context usage: %+v", clcu)
	}
}
