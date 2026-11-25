package launch

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"testing"

	"github.com/DDGRCF/sidekick.server/internal/state"
)

func repoRoot(t *testing.T) string {
	t.Helper()
	// internal/launch -> ../../.. is sidekick.nvim
	root, err := filepath.Abs(filepath.Join("..", "..", "..", ".."))
	if err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(root, "sk", "cli", "remote.lua")); err != nil {
		t.Skipf("sidekick.nvim repo not found at %s: %v", root, err)
	}
	return root
}

func TestLauncherPrepareAndCleanup(t *testing.T) {
	if _, err := exec.LookPath("nvim"); err != nil {
		t.Skip("nvim not installed")
	}
	xdgState := t.TempDir()
	t.Setenv("XDG_STATE_HOME", xdgState)
	t.Setenv("NVIM_APPNAME", "nvim")

	repo := repoRoot(t)
	l := New(repo, "")
	ctx := context.Background()

	spec, err := l.Prepare(ctx, "codex", repo, "", "deadbeef")
	if err != nil {
		t.Fatal(err)
	}
	if spec.SID == "" || len(spec.Cmd) == 0 || spec.Cmd[0] != "codex" {
		t.Fatalf("unexpected spec: %+v", spec)
	}

	stateDir, err := state.DefaultDir()
	if err != nil {
		t.Fatal(err)
	}
	recs, err := state.List(stateDir)
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 1 || recs[0].Key != spec.SID {
		t.Fatalf("state.List = %+v, want key %q", recs, spec.SID)
	}

	if err := l.Cleanup(ctx, spec.SID); err != nil {
		t.Fatal(err)
	}
	recs, err = state.List(stateDir)
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 0 {
		t.Fatalf("expected state cleaned up, got %+v", recs)
	}
}
