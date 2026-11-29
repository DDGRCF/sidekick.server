package mux

import (
	"context"
	"errors"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestStripANSI(t *testing.T) {
	in := "\x1b[32mcodex 59bb842411d a947bb91\x1b[0m [Created 1m ago]"
	got := StripANSI(in)
	want := "codex 59bb842411d a947bb91 [Created 1m ago]"
	if got != want {
		t.Fatalf("StripANSI = %q, want %q", got, want)
	}
}

func TestZellijUnsupportedOps(t *testing.T) {
	z := NewZellij()
	ctx := context.Background()
	if _, err := z.Start(ctx, StartSpec{}); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Start err = %v, want ErrUnsupported", err)
	}
}

func TestZellijInputMissingSession(t *testing.T) {
	z := NewZellij()
	ctx := context.Background()
	if err := z.Input(ctx, "sidekick-no-such-session", "hi", true, false); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Input err = %v, want ErrNotFound", err)
	}
	if err := z.Keys(ctx, "sidekick-no-such-session", nil); err != nil {
		t.Fatalf("Keys with no keys should be a no-op, got %v", err)
	}
	if err := z.Keys(ctx, "sidekick-no-such-session", []sidekickv1.Key{sidekickv1.Key_KEY_ENTER}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Keys err = %v, want ErrNotFound", err)
	}
}
