package mux

import (
	"bytes"
	"context"
	"fmt"
	"os/exec"
	"regexp"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

var ansiCSIRe = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]`)

// Zellij implements read-only inspection and stop for Zellij sessions.
// Remote creation and input are unsupported in v1 (see remote-sync-server.md §3.3).
type Zellij struct {
	Binary string
}

// NewZellij creates a Zellij backend.
func NewZellij() *Zellij {
	return &Zellij{Binary: "zellij"}
}

// Name returns "zellij".
func (z *Zellij) Name() string {
	return "zellij"
}

func (z *Zellij) bin() string {
	if z.Binary != "" {
		return z.Binary
	}
	return "zellij"
}

// StripANSI removes ANSI escape sequences from s.
func StripANSI(s string) string {
	return ansiCSIRe.ReplaceAllString(s, "")
}

func (z *Zellij) run(ctx context.Context, args ...string) ([]byte, []byte, error) {
	cmd := exec.CommandContext(ctx, z.bin(), args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	return stdout.Bytes(), stderr.Bytes(), err
}

// List lists active sidekick zellij sessions.
func (z *Zellij) List(ctx context.Context) ([]Session, error) {
	out, stderr, err := z.run(ctx, "list-sessions", "-ns")
	if err != nil {
		// zellij exits non-zero when no sessions exist or binary missing;
		// fallback to plain `list-sessions` if `-ns` is unsupported.
		s := strings.ToLower(string(stderr))
		if strings.Contains(s, "no active zellij") || strings.Contains(s, "exited") {
			return nil, nil
		}
		out2, stderr2, err2 := z.run(ctx, "list-sessions")
		if err2 != nil {
			if strings.Contains(strings.ToLower(string(stderr2)), "no active") {
				return nil, nil
			}
			return nil, nil
		}
		out = out2
	}

	var sessions []Session
	for _, raw := range strings.Split(string(out), "\n") {
		line := strings.TrimSpace(StripANSI(raw))
		if line == "" {
			continue
		}
		if strings.Contains(line, "(EXITED") {
			continue
		}
		// Plain `list-sessions` prints "<name> [Created ...]" whereas `-ns` prints "<name>".
		name := line
		if idx := strings.Index(line, " [Created "); idx > 0 {
			name = strings.TrimSpace(line[:idx])
		}
		parsed, ok := sid.Parse(name)
		if !ok {
			continue
		}
		sessions = append(sessions, Session{
			ID:         name,
			Tool:       parsed.Tool,
			InstanceID: parsed.InstanceID,
			Backend:    sidekickv1.Backend_BACKEND_ZELLIJ,
		})
	}
	return sessions, nil
}

// Start returns ErrUnsupported for zellij in v1.
func (z *Zellij) Start(_ context.Context, _ StartSpec) (Session, error) {
	return Session{}, ErrUnsupported
}

// Capture dumps the focused pane screen of a zellij session.
func (z *Zellij) Capture(ctx context.Context, id string, _ int) (ScreenCapture, error) {
	out, stderr, err := z.run(ctx, "-s", id, "action", "dump-screen", "-f")
	if err != nil {
		s := strings.ToLower(string(stderr))
		if strings.Contains(s, "not found") || strings.Contains(s, "no session") {
			return ScreenCapture{}, ErrNotFound
		}
		return ScreenCapture{}, fmt.Errorf("zellij dump-screen: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return ScreenCapture{ANSI: out}, nil
}

// Input returns ErrUnsupported for zellij in v1.
func (z *Zellij) Input(_ context.Context, _, _ string, _, _ bool) error {
	return ErrUnsupported
}

// Keys returns ErrUnsupported for zellij in v1.
func (z *Zellij) Keys(_ context.Context, _ string, _ []sidekickv1.Key) error {
	return ErrUnsupported
}

// Stop kills the zellij session.
func (z *Zellij) Stop(ctx context.Context, id string) error {
	if _, stderr, err := z.run(ctx, "kill-session", id); err != nil {
		s := strings.ToLower(string(stderr))
		if strings.Contains(s, "not found") || strings.Contains(s, "no session") {
			return ErrNotFound
		}
		return fmt.Errorf("zellij kill-session: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return nil
}
