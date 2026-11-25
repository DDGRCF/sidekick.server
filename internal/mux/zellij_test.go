package mux

import (
	"context"
	"errors"
	"testing"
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
	if err := z.Input(ctx, "x", "hi", true, false); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Input err = %v, want ErrUnsupported", err)
	}
	if err := z.Keys(ctx, "x", nil); !errors.Is(err, ErrUnsupported) {
		t.Fatalf("Keys err = %v, want ErrUnsupported", err)
	}
}
