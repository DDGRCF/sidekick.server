// Package mux abstracts terminal multiplexers (tmux and zellij) for sidekick-bridge.
package mux

import (
	"context"
	"errors"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

var (
	// ErrNotFound indicates the target mux session does not exist.
	ErrNotFound = errors.New("mux session not found")
	// ErrUnsupported indicates the mux backend does not support the requested operation.
	ErrUnsupported = errors.New("operation unsupported by mux backend")
	// ErrInvalidKey indicates a key enum value is not in the allowlist.
	ErrInvalidKey = errors.New("invalid or unsupported key")
)

// Session describes a live multiplexer session managed by sidekick.
type Session struct {
	ID                 string
	Tool               string
	Cwd                string
	InstanceID         string
	AttachedLocally    bool
	AttachedCount      int
	LastActivityUnixMs int64
	Windows            int
	PaneID             string
	PanePID            int
	// Dead reports that the multiplexer still holds the session while the
	// process it was created for has exited (`remain-on-exit`, or a pane that
	// dropped back to a shell). Such a session can still be attached to, but it
	// no longer runs the agent, so nothing may treat it as a live owner.
	Dead    bool
	Backend sidekickv1.Backend
}

// StartSpec describes how to launch a new mux session. Env values equal to nil
// indicate variables that should be unset (-u).
type StartSpec struct {
	SID      string
	Cwd      string
	Cmd      []string
	Env      map[string]*string
	MuxFocus bool
	Cols     uint32
	Rows     uint32
}

// ScreenCapture contains a full terminal screen snapshot with ANSI SGR escapes.
type ScreenCapture struct {
	ANSI      []byte
	Cols      uint32
	Rows      uint32
	CursorRow uint32
	CursorCol uint32
}

// Backend defines the multiplexer operations supported by sidekick-bridge.
type Backend interface {
	Name() string
	List(ctx context.Context) ([]Session, error)
	Start(ctx context.Context, spec StartSpec) (Session, error)
	Capture(ctx context.Context, id string, lines int) (ScreenCapture, error)
	Input(ctx context.Context, id, text string, submit, muxFocus bool) error
	Keys(ctx context.Context, id string, keys []sidekickv1.Key) error
	Stop(ctx context.Context, id string) error
}
