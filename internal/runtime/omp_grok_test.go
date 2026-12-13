package runtime

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestResolveToolBinaryUserDirs(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("PATH", t.TempDir())
	t.Setenv("BUN_INSTALL", "")
	t.Setenv("GROK_HOME", "")

	bunOmp := filepath.Join(home, ".bun", "bin", "omp")
	grokBin := filepath.Join(home, ".grok", "bin", "grok")
	for _, p := range []string{bunOmp, grokBin} {
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte("#!/bin/sh\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}

	gotOmp, err := ResolveToolBinary("omp")
	if err != nil || gotOmp != bunOmp {
		t.Fatalf("ResolveToolBinary(omp) = (%q, %v), want %q", gotOmp, err, bunOmp)
	}
	gotGrok, err := ResolveToolBinary("grok")
	if err != nil || gotGrok != grokBin {
		t.Fatalf("ResolveToolBinary(grok) = (%q, %v), want %q", gotGrok, err, grokBin)
	}
}

func TestParseOmpUsageJSON(t *testing.T) {
	sample := []byte(`{
		"generatedAt": 1796528792255,
		"reports": [
			{
				"provider": "openai-codex",
				"fetchedAt": 1796528777226,
				"limits": [
					{
						"id": "openai-codex:primary",
						"label": "30 days",
						"window": {"id": "30d", "label": "30 days", "durationMs": 2592000000, "resetsAt": 1798033851000},
						"amount": {"used": 4, "limit": 100, "remaining": 96, "usedFraction": 0.04, "remainingFraction": 0.96}
					}
				],
				"metadata": {"planType": "free"}
			},
			{
				"provider": "anthropic",
				"fetchedAt": 1796528780000,
				"limits": [
					{
						"id": "anthropic:5h",
						"label": "5 hours",
						"window": {"id": "5h", "label": "5 hours", "durationMs": 18000000, "resetsAt": 1796540000000},
						"amount": {"usedFraction": 0.25}
					}
				],
				"metadata": {"planType": "max"}
			}
		]
	}`)

	for _, model := range []string{"", "google/gemini"} {
		if q := parseOmpUsageJSON(sample, model, 0); q.GetPlan() != "" || len(q.GetWindows()) != 2 {
			t.Fatalf("ambiguous plan for %q: %v", model, q)
		}
	}
	q := parseOmpUsageJSON(sample, "anthropic/claude-opus-4-6", 0)
	if q == nil || len(q.GetWindows()) != 2 {
		t.Fatalf("expected 2 quota windows, got %+v", q)
	}
	if q.GetPlan() != "max" {
		t.Fatalf("expected active provider plan 'max', got %q", q.GetPlan())
	}
	if w0 := q.GetWindows()[0]; w0.GetLabel() != "Claude 5h" || w0.GetUsedPercent() != 25 || w0.GetResetsAtUnixSec() != 1796540000 {
		t.Fatalf("expected Claude 5h window first, got %+v", w0)
	}
	if w1 := q.GetWindows()[1]; w1.GetLabel() != "Codex 30d" || w1.GetUsedPercent() != 4 || w1.GetResetsAtUnixSec() != 1798033851 {
		t.Fatalf("unexpected second window: %+v", w1)
	}
}

func TestOmpRPCSessionUsageQuotaThinkingAndBtw(t *testing.T) {
	dir := t.TempDir()
	fakeOmp := filepath.Join(dir, "fake_omp.py")
	script := `#!/usr/bin/env python3
import sys, json

if "usage" in sys.argv:
    print(json.dumps({
        "generatedAt": 1796528792255,
        "reports": [{
            "provider": "openai-codex",
            "fetchedAt": 1796528790000,
            "limits": [{
                "id": "openai-codex:primary",
                "window": {"id": "30d", "label": "30 days", "durationMs": 2592000000, "resetsAt": 1798033851000},
                "amount": {"usedFraction": 0.12}
            }],
            "metadata": {"planType": "plus"}
        }]
    }))
    sys.exit(0)

if "-p" in sys.argv:
    prompt = sys.stdin.read()
    assert "--no-session" in sys.argv and "--no-tools" in sys.argv, sys.argv
    assert "OMP 怎么算额度" in prompt, prompt
    print("OMP 走 usage --json。")
    sys.exit(0)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    t = req.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":rid,"command":"get_available_thinking_levels","success":False,"error":"Unknown command"}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":rid,"command":"get_available_models","success":True,"data":{"models":[
            {"id":"gpt-5.6-luna","provider":"openai-codex","name":"GPT-5.6 Luna","reasoning":True,"contextWindow":272000,"thinking":{"mode":"effort","efforts":["low","medium","high","xhigh","max"]}}
        ]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":rid,"command":"get_state","success":True,"data":{"model":{"id":"gpt-5.6-luna","provider":"openai-codex","name":"GPT-5.6 Luna","reasoning":True,"contextWindow":272000,"thinking":{"efforts":["low","medium","high","xhigh","max"]}},"thinkingLevel":"high","isStreaming":False,"sessionId":"omp-s1"}}), flush=True)
    elif t == "get_session_stats":
        print(json.dumps({"type":"response","id":rid,"command":"get_session_stats","success":True,"data":{"tokens":{"input":8000,"output":400,"cacheRead":2000,"cacheWrite":0,"total":10400},"cost":0.025,"contextUsage":{"tokens":10400,"contextWindow":272000,"percent":3.8}}}), flush=True)
`
	if err := os.WriteFile(fakeOmp, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeOmp}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "omp", dir, "", "o0000001")
	if err != nil {
		t.Fatalf("start omp: %v", err)
	}
	defer func() { _ = sess.Close() }()

	cfg := sess.Config()
	if !slices.Equal(cfg.GetAvailableThinkingLevels(), []string{"off", "low", "medium", "high", "xhigh", "max"}) {
		t.Fatalf("unexpected omp thinking levels: %v", cfg.GetAvailableThinkingLevels())
	}

	if refresher, ok := sess.(UsageRefresher); ok {
		refresher.RefreshUsage(context.Background())
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 10400 || cu.GetMaxTokens() != 272000 || cu.GetPercent() != 4 || !cu.GetHasCost() {
		t.Fatalf("unexpected omp context usage: %+v", cu)
	}
	q := sess.Config().GetQuota()
	if q == nil || len(q.GetWindows()) != 1 || q.GetWindows()[0].GetLabel() != "Codex 30d" || q.GetWindows()[0].GetUsedPercent() != 12 {
		t.Fatalf("unexpected omp quota: %+v", q)
	}

	if err := sess.SendPrompt(context.Background(), "/btw OMP 怎么算额度"); err != nil {
		t.Fatalf("/btw omp: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	foundBtw := false
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() == sidekickv1.Role_ROLE_ASSISTANT && len(m.GetParts()) > 0 &&
				strings.Contains(m.GetParts()[0].GetText().GetText(), "OMP 走 usage --json。") {
				foundBtw = true
				break
			}
		}
		if foundBtw {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !foundBtw {
		t.Fatalf("expected formatted omp /btw reply")
	}
}

func TestGrokACPUsageCostAndDevinSubagentGuard(t *testing.T) {
	dir := t.TempDir()
	fakeGrok := filepath.Join(dir, "fake_grok.py")
	script := `#!/usr/bin/env python3
import sys, json

if "-p" in sys.argv:
    prompt = sys.stdin.read()
    assert "--tools" in sys.argv, sys.argv
    assert "Grok 上下文是多少" in prompt, prompt
    print("256K 上下文。")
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
    elif m == "authenticate":
        assert req["params"]["methodId"] == "cached_token"
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"_meta":{"auth_mode":"Oidc"}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "sessionId":"grok-s1",
            "models":{"currentModelId":"grok-4.7","availableModels":[{"modelId":"grok-4.7","name":"Grok 4.7","_meta":{"totalContextTokens":256000}}]},
            "configOptions":[
                {"id":"model","category":"model","currentValue":"grok-4.7","options":[{"value":"grok-4.7","name":"Grok 4.7"}]},
                {"id":"reasoning_effort","category":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}
            ]
        }}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"grok-s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}), flush=True)
        # Emit duplicate prompt usage via turn_completed and final result to ensure cost is not double-counted.
        print(json.dumps({"jsonrpc":"2.0","method":"_x.ai/session_notification","params":{"sessionId":"grok-s1","update":{"sessionUpdate":"turn_completed","prompt_id":"p-1","usage":{"inputTokens":50000,"outputTokens":1200,"cachedReadTokens":10000,"cacheCreationTokens":0,"totalTokens":51200,"costUsdTicks":250000000}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn","_meta":{"promptId":"p-1","totalTokens":51200,"usage":{"inputTokens":50000,"outputTokens":1200,"cachedReadTokens":10000,"cacheCreationTokens":0,"totalTokens":51200,"costUsdTicks":250000000}}}}), flush=True)
`
	if err := os.WriteFile(fakeGrok, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	mgr := NewManager(dir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeGrok}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})

	sess, err := mgr.Start(context.Background(), "grok", dir, "", "g0000001")
	if err != nil {
		t.Fatalf("start grok: %v", err)
	}
	defer func() { _ = sess.Close() }()

	if err := sess.SendPrompt(context.Background(), "hello"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if u := sess.Config().GetContextUsage(); u != nil && u.GetPercent() == 20 && u.GetHasCost() {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	cu := sess.Config().GetContextUsage()
	if cu == nil || cu.GetUsedTokens() != 51200 || cu.GetMaxTokens() != 256000 || cu.GetPercent() != 20 || cu.GetCacheReadTokens() != 10000 {
		t.Fatalf("unexpected grok context usage: %+v", cu)
	}
	if cu.GetCostUsd() < 0.0249 || cu.GetCostUsd() > 0.0251 {
		t.Fatalf("expected non-duplicated costUsd 0.025, got %v", cu.GetCostUsd())
	}

	// Verify Devin subagent usage_update does not overwrite primary session context usage.
	acpSess := sess.(*acpRPCSession)
	acpSess.handleSessionUpdate([]byte(`{"update":{"sessionUpdate":"usage_update","used":9000,"size":262144,"_meta":{"cognition.ai/subagent_context":{"parentAgentId":"root"}}}}`))
	if after := sess.Config().GetContextUsage(); after.GetUsedTokens() != 51200 {
		t.Fatalf("subagent usage_update overwrote primary context usage: %+v", after)
	}

	if err := sess.SendPrompt(context.Background(), "/btw Grok 上下文是多少"); err != nil {
		t.Fatalf("/btw grok: %v", err)
	}
	deadline = time.Now().Add(3 * time.Second)
	foundBtw := false
	for time.Now().Before(deadline) {
		for _, m := range sess.Messages(0, 50) {
			if m.GetRole() == sidekickv1.Role_ROLE_ASSISTANT && len(m.GetParts()) > 0 &&
				strings.Contains(m.GetParts()[0].GetText().GetText(), "256K 上下文。") {
				foundBtw = true
				break
			}
		}
		if foundBtw {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if !foundBtw {
		t.Fatalf("expected formatted grok /btw reply")
	}
}

func TestOMPPlanOnly(t *testing.T) {
	q := parseOmpUsageJSON([]byte(`{"reports":[{"provider":"openai-codex","metadata":{"planType":"plus"}}]}`), "openai-codex/gpt-5", 10)
	if q.GetPlan() != "plus" || len(q.Windows) != 0 {
		t.Fatal(q)
	}
}
