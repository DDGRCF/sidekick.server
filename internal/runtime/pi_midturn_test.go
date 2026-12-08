package runtime

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// piMidTurnStub records every set_thinking_level it receives and can be held in a running turn so
// the mid-turn path is exercised. `prompt` starts a turn that only ends when the harness sends
// "release", which keeps isStreaming true while the test changes the level.
const piMidTurnStub = `
import json, sys

cur = {"lvl": "high", "streaming": False}
log = open("/tmp/pi-midturn-log.txt", "w", buffering=1)

for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"levels":["off","low","medium","high","xhigh"]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"model":{"provider":"openai","id":"gpt-5","reasoning":True},
                                  "thinkingLevel":cur["lvl"],"isStreaming":cur["streaming"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,
                          "data":{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":True}]}}), flush=True)
    elif t == "set_thinking_level":
        cur["lvl"] = msg["level"]
        log.write("set " + msg["level"] + " streaming=" + str(cur["streaming"]).lower() + "\n")
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{}}), flush=True)
    elif t == "prompt":
        cur["streaming"] = True
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"message_start","message":{"role":"assistant","model":"gpt-5"}}), flush=True)
        # Stay "running" until the harness reads the log and sends another prompt.
        print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"working"}}), flush=True)
`

func startMidTurnSession(t *testing.T) Session {
	t.Helper()
	_ = os.Remove("/tmp/pi-midturn-log.txt")
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"pi": piMidTurnStub}))
	t.Cleanup(mgr.CloseAll)

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	t.Cleanup(cancel)
	sess, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatalf("start: %v", err)
	}
	return sess
}

// The regression: changing the level while a turn is running used to only stage the value, so the
// agent never saw it and the slider showed a level that did not exist. Pi accepts
// set_thinking_level mid-turn, so it must be sent immediately.
func TestPiThinkingLevelAppliesWhileRunning(t *testing.T) {
	sess := startMidTurnSession(t)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	if err := sess.SendPrompt(ctx, "start a long turn"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	waitFor(t, 5*time.Second, func() bool { return sess.Config().GetIsRunning() })

	if _, err := sess.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId:     sess.ID(),
		ThinkingLevel: "xhigh",
	}); err != nil {
		t.Fatalf("SetConfig: %v", err)
	}

	// Give the agent a moment to handle the command, then assert it was actually delivered.
	waitFor(t, 5*time.Second, func() bool {
		raw, err := os.ReadFile("/tmp/pi-midturn-log.txt")
		return err == nil && strings.Contains(string(raw), "set xhigh")
	})
	raw, _ := os.ReadFile("/tmp/pi-midturn-log.txt")
	if !strings.Contains(string(raw), "streaming=true") {
		t.Fatalf("expected the set to land while streaming, got %q", string(raw))
	}
	if got := sess.Config().GetThinkingLevel(); got != "xhigh" {
		t.Fatalf("config level = %q, want xhigh", got)
	}
}

// A model swap still has to be staged: interrupting the running answer to switch models would
// throw away work the user is watching.
func TestPiModelChangeStaysStagedWhileRunning(t *testing.T) {
	sess := startMidTurnSession(t)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	if err := sess.SendPrompt(ctx, "start a long turn"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
	waitFor(t, 5*time.Second, func() bool { return sess.Config().GetIsRunning() })

	pi := sess.(*piRPCSession)
	if _, err := sess.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId: sess.ID(),
		Model:     "gpt-5.6-luna",
	}); err != nil {
		t.Fatalf("SetConfig: %v", err)
	}

	pi.stagedMu.Lock()
	stagedModel := pi.stagedModel
	pi.stagedMu.Unlock()
	if stagedModel != "gpt-5.6-luna" {
		t.Fatalf("stagedModel = %q, want gpt-5.6-luna (must not apply mid-turn)", stagedModel)
	}
	raw, _ := os.ReadFile("/tmp/pi-midturn-log.txt")
	if strings.Contains(string(raw), "set_model") {
		t.Fatalf("set_model must not be sent mid-turn, log=%q", string(raw))
	}
}

func waitFor(t *testing.T, timeout time.Duration, cond func() bool) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if cond() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("condition not met before timeout")
}
