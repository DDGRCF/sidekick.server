package runtime

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

// piThinkingStub is a Pi RPC agent that records every set_thinking_level it receives and answers
// get_state with its current level. It exists so the start-time reconciliation is exercised through
// the real process plumbing rather than against a mock.
const piThinkingStub = `
import json, sys

cur = {"lvl": "medium"}

for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"levels":["off","low","medium","high","xhigh"]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"model":{"provider":"openai","id":"gpt-5","reasoning":True},
                                  "thinkingLevel":cur["lvl"],"isStreaming":False}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":True}]}}), flush=True)
    elif t == "set_thinking_level":
        cur["lvl"] = msg["level"]
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{}}), flush=True)
`

func startStubPi(t *testing.T, override string) Session {
	t.Helper()
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"pi": piThinkingStub}))
	if override != "" {
		mgr.WithDefaultThinkingLevels(override, nil)
	}
	t.Cleanup(mgr.CloseAll)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	t.Cleanup(cancel)
	sess, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatalf("start pi: %v", err)
	}
	return sess
}

// The whole point of the feature: an explicit bridge default must reach the agent process, not just
// the in-memory config the UI reads.
func TestStartPushesBridgeThinkingOverrideToAgent(t *testing.T) {
	sess := startStubPi(t, "xhigh")
	if got := sess.Config().GetThinkingLevel(); got != "xhigh" {
		t.Fatalf("thinking level = %q, want xhigh (stub should have applied it)", got)
	}
}

// Without an override the agent keeps whatever it reported, which is what lets each agent's own
// config file stay authoritative.
func TestStartLeavesAgentReportedLevelAlone(t *testing.T) {
	sess := startStubPi(t, "")
	if got := sess.Config().GetThinkingLevel(); got != "medium" {
		t.Fatalf("thinking level = %q, want the stub's own medium", got)
	}
}

// A level the model does not advertise must be clamped through the same path, not passed through.
func TestStartClampsUnsupportedOverride(t *testing.T) {
	sess := startStubPi(t, "max")
	if got := sess.Config().GetThinkingLevel(); got != "xhigh" {
		t.Fatalf("thinking level = %q, want xhigh (max is not advertised)", got)
	}
}

// Resuming must never rewrite the settings a transcript was recorded with, even with an override.
func TestStartDoesNotRewriteResumedSession(t *testing.T) {
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"pi": piThinkingStub}))
	mgr.WithDefaultThinkingLevels("low", nil)
	mgr.WithAgentDefaultProvider(func(string) AgentDefault {
		return AgentDefault{Model: "openai/gpt-5", ThinkingLevel: "xhigh"}
	})
	t.Cleanup(mgr.CloseAll)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	// The fake command factory ignores argv, so this exercises the real resume guard without a
	// history registry: both the bridge fallback and the phone default must leave the value alone.
	sess, err := mgr.Start(ctx, "pi", ws, "conv-existing", "")
	if err != nil {
		t.Fatal(err)
	}
	if got := sess.Config().GetThinkingLevel(); got != "medium" {
		t.Fatalf("resumed level = %q, want untouched medium", got)
	}
}
