package runtime

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestOpencodeUsesACPDriver(t *testing.T) {
	dir := t.TempDir()
	fake := filepath.Join(dir, "fake_opencode.py")
	script := `#!/usr/bin/env python3
import sys, json
assert sys.argv[1:2] == ["acp"], sys.argv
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
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{
            "sessionId":"ses_test",
            "configOptions":[
                {"id":"model","category":"model","currentValue":"opencode/test","options":[{"value":"opencode/test","name":"Test"}]},
                {"id":"mode","category":"mode","currentValue":"build","options":[{"value":"build","name":"build"}]}
            ]
        }}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_test","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}), flush=True)
`
	if err := os.WriteFile(fake, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(dir, nil)
	if !mgr.Supports("opencode") {
		t.Fatalf("opencode must report runtime support")
	}
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fake}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})
	sess, err := mgr.Start(context.Background(), "opencode", dir, "", "oc000001")
	if err != nil {
		t.Fatalf("start opencode: %v", err)
	}
	defer func() { _ = sess.Close() }()
	if got := sess.Config().GetModel(); got != "opencode/test" {
		t.Fatalf("model = %q", got)
	}
	if err := sess.SendPrompt(context.Background(), "hi"); err != nil {
		t.Fatalf("SendPrompt: %v", err)
	}
}

func TestOpencodeBtwCommandSpec(t *testing.T) {
	bin, args, positional, ok := btwCommandSpec("opencode", "opencode/free")
	if !ok || bin != "opencode" || !positional {
		t.Fatalf("btw spec = (%q, %v, positional=%v, ok=%v)", bin, args, positional, ok)
	}
	joined := strings.Join(args, " ")
	for _, want := range []string{"run", "--title sidekick btw", "--model opencode/free"} {
		if !strings.Contains(joined, want) {
			t.Fatalf("args %q missing %q", joined, want)
		}
	}
}
