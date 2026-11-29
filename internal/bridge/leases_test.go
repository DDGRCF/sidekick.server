package bridge

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

// setupOwnerAttachEnv builds a service whose mux backend owns one session that
// nvim state binds to conversation conv-1.
func setupOwnerAttachEnv(t *testing.T, convID string) (*Service, *handoverMux, string, string) {
	t.Helper()
	ws := t.TempDir()
	stateDir := t.TempDir()
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"pi"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")

	key, err := sid.SID("pi", ws, "")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(map[string]any{
		"tool": "pi",
		"cwd":  ws,
		"conversation": map[string]any{
			"id":        convID,
			"provider":  "pi",
			"resumable": true,
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(stateDir, key+".json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	hm := &handoverMux{
		sessions: map[string]mux.Session{
			key: {ID: key, Tool: "pi", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
		screens: map[string]string{key: ""},
	}
	svc.Tmux = hm
	return svc, hm, ws, key
}

func countSpawnsFactory(svc *Service, spawns *atomic.Int32, script string) {
	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, _, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		spawns.Add(1)
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+script)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})
}

const piOwnerScript = `
import json, sys

for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"model":{},"thinkingLevel":"off","isStreaming":False,"sessionId":"conv-1"}}), flush=True)
`

func TestStartSessionAttachExistingReturnsMuxOwner(t *testing.T) {
	svc, _, ws, key := setupOwnerAttachEnv(t, "conv-1")
	defer svc.Close()
	var spawns atomic.Int32
	countSpawnsFactory(svc, &spawns, piOwnerScript)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	sess, err := svc.StartSession(ctx, "phone-1", "pi", ws, "conv-1", "", true)
	if err != nil {
		t.Fatal(err)
	}
	if sess.GetId() != key {
		t.Fatalf("expected attach to mux owner %q, got %q", key, sess.GetId())
	}
	if sess.GetBackend() != sidekickv1.Backend_BACKEND_TMUX {
		t.Fatalf("expected tmux backend, got %v", sess.GetBackend())
	}
	if got := spawns.Load(); got != 0 {
		t.Fatalf("attach must not spawn a runtime agent, spawned %d", got)
	}
}

func TestStartSessionWithoutAttachStartsRuntimeAlongsideMuxOwner(t *testing.T) {
	svc, _, ws, key := setupOwnerAttachEnv(t, "conv-1")
	defer svc.Close()
	var spawns atomic.Int32
	countSpawnsFactory(svc, &spawns, piOwnerScript)

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess, err := svc.StartSession(ctx, "phone-1", "pi", ws, "conv-1", "", false)
	if err != nil {
		t.Fatal(err)
	}
	if sess.GetId() == key {
		t.Fatalf("takeover must not return the mux owner session %q", key)
	}
	if got := spawns.Load(); got != 1 {
		t.Fatalf("expected exactly one runtime spawn, got %d", got)
	}
}

func TestStartSessionAttachFallsThroughWhenNoOwner(t *testing.T) {
	// No mux session exists for the conversation: attach_existing must degrade
	// to a normal runtime start rather than failing.
	svc, hm, ws, _ := setupOwnerAttachEnv(t, "conv-1")
	hm.sessions = map[string]mux.Session{}
	defer svc.Close()
	var spawns atomic.Int32
	countSpawnsFactory(svc, &spawns, piOwnerScript)

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess, err := svc.StartSession(ctx, "phone-1", "pi", ws, "conv-1", "", true)
	if err != nil {
		t.Fatal(err)
	}
	if sess.GetBackend() != sidekickv1.Backend_BACKEND_RPC {
		t.Fatalf("expected fresh rpc session, got backend %v", sess.GetBackend())
	}
	if got := spawns.Load(); got != 1 {
		t.Fatalf("expected one runtime spawn, got %d", got)
	}
}
