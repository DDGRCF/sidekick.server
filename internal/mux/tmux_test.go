package mux

import (
	"context"
	"errors"
	"fmt"
	"os/exec"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

func testTmux(t *testing.T) *Tmux {
	t.Helper()
	if _, err := exec.LookPath("tmux"); err != nil {
		t.Skip("tmux not installed")
	}
	socket := fmt.Sprintf("sidekick-test-%d", time.Now().UnixNano())
	tm := NewTmux(socket)
	t.Cleanup(func() {
		_, _, _ = tm.run(context.Background(), nil, "kill-server")
	})
	return tm
}

func TestTmuxLifecycleAndExactTarget(t *testing.T) {
	tm := testTmux(t)
	ctx := context.Background()
	cwd := t.TempDir()

	sidBase, err := sid.SID("codex", cwd, "")
	if err != nil {
		t.Fatal(err)
	}
	sidFull, err := sid.SID("codex", cwd, "deadbeef")
	if err != nil {
		t.Fatal(err)
	}

	// Start two sessions sharing the same prefix to verify exact "=name" targeting.
	sFull, err := tm.Start(ctx, StartSpec{
		SID: sidFull,
		Cwd: cwd,
		Cmd: []string{"sh", "-c", "echo READY_FULL; cat"},
	})
	if err != nil {
		t.Fatal(err)
	}
	if sFull.ID != sidFull || sFull.Backend != sidekickv1.Backend_BACKEND_TMUX {
		t.Fatalf("unexpected started session: %+v", sFull)
	}

	val := "bar"
	_, err = tm.Start(ctx, StartSpec{
		SID: sidBase,
		Cwd: cwd,
		Cmd: []string{"sh", "-c", "echo READY_BASE:$FOO; cat"},
		Env: map[string]*string{"FOO": &val, "UNSET_ME": nil},
	})
	if err != nil {
		t.Fatal(err)
	}

	// Create a non-sidekick session to verify List filters it out.
	if _, stderr, err := tm.run(ctx, nil, "new-session", "-d", "-s", "unrelated-session", "-c", cwd, "sleep", "30"); err != nil {
		t.Fatalf("create unrelated session: %v (%s)", err, string(stderr))
	}

	sessions, err := tm.List(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if len(sessions) != 2 {
		t.Fatalf("got %d sessions, want 2: %+v", len(sessions), sessions)
	}

	// Send input only to sidBase; sidFull must not receive it.
	if err := tm.Input(ctx, sidBase, "hello-from-test", true, false); err != nil {
		t.Fatal(err)
	}

	var baseCap ScreenCapture
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		baseCap, err = tm.Capture(ctx, sidBase, 200)
		if err == nil && strings.Contains(string(baseCap.ANSI), "hello-from-test") {
			break
		}
		time.Sleep(50 * time.Millisecond)
	}
	if !strings.Contains(string(baseCap.ANSI), "READY_BASE:bar") || !strings.Contains(string(baseCap.ANSI), "hello-from-test") {
		t.Fatalf("base capture missing expected text: %q", string(baseCap.ANSI))
	}

	fullCap, err := tm.Capture(ctx, sidFull, 200)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(fullCap.ANSI), "hello-from-test") {
		t.Fatalf("exact target failed: sidFull received sidBase input: %q", string(fullCap.ANSI))
	}

	// Reject invalid keys.
	if err := tm.Keys(ctx, sidBase, []sidekickv1.Key{sidekickv1.Key_KEY_UNSPECIFIED}); !errors.Is(err, ErrInvalidKey) {
		t.Fatalf("expected ErrInvalidKey, got %v", err)
	}

	// Send Ctrl-C to terminate cat, then Stop sidFull.
	if err := tm.Keys(ctx, sidBase, []sidekickv1.Key{sidekickv1.Key_KEY_CTRL_C}); err != nil {
		t.Fatal(err)
	}
	if err := tm.Stop(ctx, sidFull); err != nil {
		t.Fatal(err)
	}
	if err := tm.Stop(ctx, sidFull); !errors.Is(err, ErrNotFound) {
		t.Fatalf("expected ErrNotFound on second stop, got %v", err)
	}
}

func TestTmuxListMarksDeadPane(t *testing.T) {
	// With remain-on-exit the tmux session survives its process. It is still
	// listable and attachable, but the agent is gone, so List must say so
	// instead of advertising a live session that only shows an empty pane.
	tm := testTmux(t)
	ctx := context.Background()
	cwd := t.TempDir()

	key, err := sid.SID("codex", cwd, "")
	if err != nil {
		t.Fatal(err)
	}
	// A global option needs a running server, and the server exits while it has
	// no sessions: park one first, then drop it.
	if _, stderr, err := tm.run(ctx, nil, "new-session", "-d", "-s", "bootstrap", "-c", cwd, "sleep", "30"); err != nil {
		t.Fatalf("bootstrap session: %v (%s)", err, string(stderr))
	}
	defer func() { _, _, _ = tm.run(context.Background(), nil, "kill-session", "-t", "=bootstrap") }()
	if _, stderr, err := tm.run(ctx, nil, "set-option", "-g", "remain-on-exit", "on"); err != nil {
		t.Fatalf("set remain-on-exit: %v (%s)", err, string(stderr))
	}
	if _, stderr, err := tm.run(ctx, nil, "new-session", "-d", "-s", key, "-c", cwd, "sh", "-c", "exit 0"); err != nil {
		t.Fatalf("new-session: %v (%s)", err, string(stderr))
	}

	var got Session
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		sessions, err := tm.List(ctx)
		if err != nil {
			t.Fatal(err)
		}
		for _, s := range sessions {
			if s.ID == key {
				got = s
			}
		}
		if got.Dead {
			break
		}
		time.Sleep(50 * time.Millisecond)
	}
	if !got.Dead {
		t.Fatalf("dead pane not reported as dead: %+v", got)
	}
}
