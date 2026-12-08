package bridge

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

const agentDefaultPiStub = `
import json, sys
cur = {"model": "gpt-5", "lvl": "medium"}
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"levels":["off","low","medium","high","xhigh","max"]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"model":{"provider":"openai","id":cur["model"],"reasoning":True},"thinkingLevel":cur["lvl"],"isStreaming":False}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":True},{"id":"gpt-5.6-luna","name":"GPT-5.6","provider":"openai","reasoning":True,"thinkingLevelMap":{"xhigh":"xhigh","max":"max"}}]}}), flush=True)
    elif t == "set_model":
        cur["model"] = msg["modelId"]
        cur["lvl"] = "medium"
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{}}), flush=True)
    elif t == "set_thinking_level":
        cur["lvl"] = msg["level"]
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{}}), flush=True)
`

func newAgentDefaultService(t *testing.T) *Service {
	t.Helper()
	ws := t.TempDir()
	svc, err := NewService(config.BridgeConfig{
		Workspaces: []string{ws},
		Tools:      []string{"pi"},
		StateDir:   t.TempDir(),
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(svc.Close)
	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, tool, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		if tool != "pi" {
			return nil, fmt.Errorf("unexpected tool %s", tool)
		}
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+agentDefaultPiStub)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})
	return svc
}

func TestAgentDefaultRPCAndFreshSessionApplication(t *testing.T) {
	svc := newAgentDefaultService(t)
	// A remembered pair outranks the lower-priority bridge/agent fallback.
	svc.Runtime.WithDefaultThinkingLevels("low", nil)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	got, err := svc.GetAgentDefault(ctx, "dev", "pi")
	if err != nil || got.GetDefault().GetModel() != "" {
		t.Fatalf("initial default = %+v, err=%v", got, err)
	}
	saved, err := svc.SetAgentDefault(ctx, "dev", &sidekickv1.SetAgentDefaultRequest{
		Tool: "pi", Model: "openai/gpt-5.6-luna", ThinkingLevel: "xhigh",
	})
	if err != nil || saved.GetDefault().GetThinkingLevel() != "xhigh" {
		t.Fatalf("saved = %+v, err=%v", saved, err)
	}

	ws := svc.Cfg.Workspaces[0]
	sess, err := svc.StartSession(ctx, "dev", "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	cfg, err := svc.GetSessionConfig(ctx, sess.GetId())
	if err != nil {
		t.Fatal(err)
	}
	if cfg.GetModel() != "openai/gpt-5.6-luna" || cfg.GetThinkingLevel() != "xhigh" {
		t.Fatalf("fresh session = %q/%q, want openai/gpt-5.6-luna/xhigh", cfg.GetModel(), cfg.GetThinkingLevel())
	}

	cleared, err := svc.ClearAgentDefault(ctx, "dev", &sidekickv1.ClearAgentDefaultRequest{Tool: "pi"})
	if err != nil || cleared.GetDefault().GetModel() != "" {
		t.Fatalf("cleared = %+v, err=%v", cleared, err)
	}
	// Clearing affects future sessions only; the running session keeps its config.
	cfg, _ = svc.GetSessionConfig(ctx, sess.GetId())
	if cfg.GetModel() != "openai/gpt-5.6-luna" || cfg.GetThinkingLevel() != "xhigh" {
		t.Fatalf("clear rewrote running session: %q/%q", cfg.GetModel(), cfg.GetThinkingLevel())
	}
	fresh, err := svc.StartSession(ctx, "dev", "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	cfg, _ = svc.GetSessionConfig(ctx, fresh.GetId())
	if cfg.GetThinkingLevel() != "low" {
		t.Fatalf("after clear fresh session = %q, want bridge fallback low", cfg.GetThinkingLevel())
	}
}

func TestAgentDefaultRPCRejectsInvalidRequests(t *testing.T) {
	svc := newAgentDefaultService(t)
	ctx := context.Background()
	if _, err := svc.SetAgentDefault(ctx, "dev", &sidekickv1.SetAgentDefaultRequest{Tool: "pi"}); err == nil {
		t.Fatal("empty model must be rejected")
	}
	if _, err := svc.SetAgentDefault(ctx, "dev", &sidekickv1.SetAgentDefaultRequest{Tool: "shell", Model: "x"}); err == nil {
		t.Fatal("non-allowlisted tool must be rejected")
	}
	if _, err := svc.GetAgentDefault(ctx, "dev", "shell"); err == nil {
		t.Fatal("non-allowlisted tool must be rejected")
	}
}
