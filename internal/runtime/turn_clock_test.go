package runtime

import (
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestSetRunningStampsTurnClock(t *testing.T) {
	b := newSessionBase(StartSpec{SID: "pi clock", Tool: "pi", Cwd: t.TempDir()}, sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS)
	b.cfg = &sidekickv1.SessionConfig{SessionId: b.sid}

	b.setRunning(true)
	started := b.cfg.GetTurnStartedUnixMs()
	if started <= 0 {
		t.Fatalf("turn clock not stamped: %d", started)
	}

	// Repeated "still running" pushes must not restart the clock, otherwise a
	// client that joins mid-turn sees the timer reset on every config push.
	time.Sleep(5 * time.Millisecond)
	b.setRunning(true)
	if got := b.cfg.GetTurnStartedUnixMs(); got != started {
		t.Fatalf("turn clock restarted: %d -> %d", started, got)
	}

	b.setRunning(false)
	if got := b.cfg.GetTurnStartedUnixMs(); got != 0 {
		t.Fatalf("idle config kept a turn clock: %d", got)
	}

	// A new turn starts a new clock.
	b.setRunning(true)
	if got := b.cfg.GetTurnStartedUnixMs(); got <= started {
		t.Fatalf("new turn reused the previous clock: %d", got)
	}
}
