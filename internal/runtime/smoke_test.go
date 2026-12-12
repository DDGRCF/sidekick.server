package runtime

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"
)

// Real-binary smoke tests for the RPC runtime drivers. They validate that the
// handshake wiring (initialize/session/new for ACP, get_state/model discovery for
// pi) still matches the actual CLI binaries on this machine — mocked tests cannot
// catch protocol drift in the real agents.
//
// These tests are opt-in: they only run when SIDEKICK_SMOKE_REAL=1 is set, they
// skip when the binary is not installed, and they never send prompts (zero model
// quota cost — handshake only).
func smokeGate(t *testing.T, bin string) {
	t.Helper()
	if os.Getenv("SIDEKICK_SMOKE_REAL") == "" {
		t.Skip("set SIDEKICK_SMOKE_REAL=1 to run real-binary smoke tests")
	}
	if _, err := exec.LookPath(bin); err != nil {
		t.Skipf("%s not installed", bin)
	}
}

func smokeStart(t *testing.T, tool string) Session {
	t.Helper()
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(ws, 0o755); err != nil {
		t.Fatal(err)
	}
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	t.Cleanup(mgr.CloseAll)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, tool, ws, "", "")
	if err != nil {
		t.Fatalf("start %s: %v", tool, err)
	}
	t.Cleanup(func() { _ = sess.Close() })
	return sess
}

func TestSmokeDevinACPHandshake(t *testing.T) {
	smokeGate(t, "devin")
	sess := smokeStart(t, "devin")
	cfg := sess.Config()
	if cfg == nil || !cfg.SupportsSteer {
		t.Fatalf("devin acp config missing or SupportsSteer=false: %+v", cfg)
	}
}

func TestSmokeAgyACPHandshake(t *testing.T) {
	smokeGate(t, "agy")
	sess := smokeStart(t, "agy")
	cfg := sess.Config()
	if cfg == nil {
		t.Fatal("agy acp config missing")
	}
	// agy session/new carries no model info; the background resume fallback must
	// populate the list once agy's async setup completes.
	deadline := time.Now().Add(90 * time.Second)
	for len(cfg.GetAvailableModels()) == 0 && time.Now().Before(deadline) {
		time.Sleep(250 * time.Millisecond)
		cfg = sess.Config()
	}
	if len(cfg.GetAvailableModels()) == 0 {
		t.Fatalf("agy reported no available models (session/resume fallback broken?), current model=%q", cfg.GetModel())
	}
	t.Logf("agy models available: %d (current %q)", len(cfg.GetAvailableModels()), cfg.GetModel())
}

func TestSmokeDevinACPLoadSession(t *testing.T) {
	smokeGate(t, "devin")
	convID := os.Getenv("SIDEKICK_SMOKE_DEVIN_LOAD_CONV")
	cwd := os.Getenv("SIDEKICK_SMOKE_DEVIN_LOAD_CWD")
	if convID == "" || cwd == "" {
		t.Skip("set SIDEKICK_SMOKE_DEVIN_LOAD_CONV and SIDEKICK_SMOKE_DEVIN_LOAD_CWD for a zero-quota load test")
	}
	tmp := t.TempDir()
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	t.Cleanup(mgr.CloseAll)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "devin", cwd, convID, "")
	if err != nil {
		t.Fatalf("load devin session %s: %v", convID, err)
	}
	t.Cleanup(func() { _ = sess.Close() })
	msgs := sess.Messages(0, 10)
	if len(msgs) == 0 {
		t.Fatalf("loaded devin session %s has no in-memory replay/history messages", convID)
	}
	for _, m := range msgs {
		if m.Seq == 0 {
			t.Fatalf("loaded devin session contains invalid zero seq: %+v", m)
		}
	}
}

func TestSmokePiRPCHandshake(t *testing.T) {
	smokeGate(t, "pi")
	sess := smokeStart(t, "pi")
	cfg := sess.Config()
	if cfg == nil {
		t.Fatal("pi rpc config missing")
	}
	if len(cfg.AvailableModels) == 0 {
		t.Log("warning: pi reported no available models")
	}
}

func TestSmokeCodexHandshake(t *testing.T) {
	smokeGate(t, "codex")
	sess := smokeStart(t, "codex")
	if sess.Config() == nil {
		t.Fatal("codex config missing")
	}
}

func TestSmokeClaudeHandshake(t *testing.T) {
	smokeGate(t, "claude")
	sess := smokeStart(t, "claude")
	if sess.Config() == nil {
		t.Fatal("claude config missing")
	}
}
