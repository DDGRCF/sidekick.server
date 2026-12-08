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

// piThinkingStub answers the Pi handshake and records the level it ends up on, so wiring from
// config.toml all the way into the agent can be asserted in one test.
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

// newServiceWithThinking builds a Service whose runtime spawns the stub instead of a real agent.
func newServiceWithThinking(t *testing.T, cfg config.BridgeConfig) *Service {
	t.Helper()
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatalf("NewService: %v", err)
	}
	t.Cleanup(svc.Close)

	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, tool, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		if tool != "pi" {
			return nil, fmt.Errorf("unexpected tool %s", tool)
		}
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+piThinkingStub)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})
	return svc
}

// config.toml's `default_thinking_level` must survive NewService and reach the agent.
func TestServiceWiresDefaultThinkingLevelFromConfig(t *testing.T) {
	ws := t.TempDir()
	svc := newServiceWithThinking(t, config.BridgeConfig{
		Workspaces:           []string{ws},
		Tools:                []string{"pi"},
		DefaultThinkingLevel: "xhigh",
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	sess, err := startStubSession(ctx, ws, svc)
	if err != nil {
		t.Fatalf("StartSession: %v", err)
	}
	if got := thinkingLevelOf(ctx, t, svc, sess); got != "xhigh" {
		t.Fatalf("thinking level = %q, want xhigh", got)
	}
}

// The per-tool map must outrank the global default all the way through the service layer.
func TestServiceWiresPerToolThinkingLevel(t *testing.T) {
	ws := t.TempDir()
	svc := newServiceWithThinking(t, config.BridgeConfig{
		Workspaces:           []string{ws},
		Tools:                []string{"pi"},
		DefaultThinkingLevel: "low",
		ToolThinkingLevels:   map[string]string{"pi": "high"},
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	sess, err := startStubSession(ctx, ws, svc)
	if err != nil {
		t.Fatalf("StartSession: %v", err)
	}
	if got := thinkingLevelOf(ctx, t, svc, sess); got != "high" {
		t.Fatalf("thinking level = %q, want per-tool high", got)
	}
}

// With no config the agent's own reported level must stand.
func TestServiceLeavesThinkingAloneWithoutOverride(t *testing.T) {
	ws := t.TempDir()
	svc := newServiceWithThinking(t, config.BridgeConfig{
		Workspaces: []string{ws},
		Tools:      []string{"pi"},
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	sess, err := startStubSession(ctx, ws, svc)
	if err != nil {
		t.Fatalf("StartSession: %v", err)
	}
	if got := thinkingLevelOf(ctx, t, svc, sess); got != "medium" {
		t.Fatalf("thinking level = %q, want the stub's medium", got)
	}
}

func startStubSession(ctx context.Context, ws string, svc *Service) (*sidekickv1.Session, error) {
	return svc.StartSession(ctx, "dev", "pi", ws, "", "")
}

// thinkingLevelOf reads the live config through the same RPC the phone uses.
func thinkingLevelOf(ctx context.Context, t *testing.T, svc *Service, sess *sidekickv1.Session) string {
	t.Helper()
	cfg, err := svc.GetSessionConfig(ctx, sess.GetId())
	if err != nil || cfg == nil {
		t.Fatalf("GetSessionConfig: %v", err)
	}
	return cfg.GetThinkingLevel()
}
