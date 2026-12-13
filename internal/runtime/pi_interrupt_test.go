package runtime

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestPiInterruptSettlesWithoutAgentEnd(t *testing.T) {
	dir := t.TempDir()
	fakePi := filepath.Join(dir, "fake-pi.py")
	script := `
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off","high"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"thinkingLevel":"high","isStreaming":False,"sessionId":"pi-stop-1"}}), flush=True)
    elif t == "prompt":
        print(json.dumps({"type":"agent_start"}), flush=True)
    elif t == "abort":
        print(json.dumps({"id":msg["id"],"type":"response","command":"abort","success":True}), flush=True)
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"late draft"}}), flush=True)
`
	if err := os.WriteFile(fakePi, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(filepath.Join(dir, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"pi": script}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "pi", dir, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := sess.SubscribeWindow(ctx, 0, 0, false)
	if err := sess.SendPrompt(ctx, "hi"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active
	})
	if err := sess.Interrupt(ctx); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 500*time.Millisecond, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
	if sess.Config().GetIsRunning() {
		t.Fatal("session still running after interrupt")
	}
	if len(sess.PendingRequests()) != 0 {
		t.Fatal("pending requests remain after interrupt")
	}
	deadline := time.After(150 * time.Millisecond)
	lastRunning := sess.Config().GetIsRunning()
	lastDraftActive := false
	for {
		select {
		case event, ok := <-ch:
			if !ok {
				return
			}
			if event.Draft != nil {
				lastDraftActive = event.Draft.Active
			}
			if event.Config != nil {
				lastRunning = event.Config.IsRunning
			}
		case <-deadline:
			if lastRunning || lastDraftActive {
				t.Fatal("late event reactivated a stopped session")
			}
			return
		}
	}
}
