package mux

import (
	"bytes"
	"context"
	"fmt"
	"os/exec"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

var ansiCSIRe = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]`)

// Zellij implements inspection, input injection, and stop for Zellij sessions.
// Remote creation remains unsupported (see remote-sync-server.md §3.3); input
// targets the session's focused pane because zellij exposes no pane addressing.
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

var (
	zellijLookOnce sync.Once
	zellijLookErr  error
)

// List lists active sidekick zellij sessions.
func (z *Zellij) List(ctx context.Context) ([]Session, error) {
	if z.bin() == "zellij" {
		zellijLookOnce.Do(func() {
			_, zellijLookErr = exec.LookPath("zellij")
		})
		if zellijLookErr != nil {
			return nil, nil
		}
	}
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
		if isZellijMissingSession(stderr) {
			return ScreenCapture{}, ErrNotFound
		}
		return ScreenCapture{}, fmt.Errorf("zellij dump-screen: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return ScreenCapture{ANSI: out}, nil
}

// Input types text into the session's focused pane via `zellij action
// write-chars` and optionally submits Enter. Unlike tmux there is no
// paste-buffer primitive, so the text is typed character by character; the
// trailing Enter is sent as a separate `write` invocation after a brief pause
// so TUIs commit the typed line before evaluating it. Note zellij targets the
// *focused* pane — sidekick mux sessions are single-agent, so this is correct
// in practice, but input can land in the wrong pane if the user manually
// focused another one inside the same zellij session.
func (z *Zellij) Input(ctx context.Context, id, text string, submit, _ bool) error {
	if text != "" {
		if _, stderr, err := z.run(ctx, "-s", id, "action", "write-chars", text); err != nil {
			if isZellijMissingSession(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("zellij write-chars: %w: %s", err, strings.TrimSpace(string(stderr)))
		} else if isZellijMissingSession(stderr) {
			// zellij reports unknown sessions on stderr but exits zero.
			return ErrNotFound
		}
	}
	if submit {
		if text != "" {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(50 * time.Millisecond):
			}
		}
		if err := z.writeBytes(ctx, id, 13); err != nil {
			return err
		}
	}
	return nil
}

func isZellijMissingSession(stderr []byte) bool {
	s := strings.ToLower(string(stderr))
	return strings.Contains(s, "not found") || strings.Contains(s, "no session") || strings.Contains(s, "no active session")
}

func (z *Zellij) writeBytes(ctx context.Context, id string, bs ...byte) error {
	args := []string{"-s", id, "action", "write"}
	for _, b := range bs {
		args = append(args, strconv.Itoa(int(b)))
	}
	_, stderr, err := z.run(ctx, args...)
	if err != nil {
		if isZellijMissingSession(stderr) {
			return ErrNotFound
		}
		return fmt.Errorf("zellij write: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	if isZellijMissingSession(stderr) {
		// zellij reports unknown sessions on stderr but exits zero.
		return ErrNotFound
	}
	return nil
}

// zellijKeyBytes maps special keys to the raw byte sequences a terminal would
// send for them.
var zellijKeyBytes = map[sidekickv1.Key][]byte{
	sidekickv1.Key_KEY_ENTER:     {13},
	sidekickv1.Key_KEY_ESCAPE:    {27},
	sidekickv1.Key_KEY_TAB:       {9},
	sidekickv1.Key_KEY_SHIFT_TAB: {27, 91, 90},
	sidekickv1.Key_KEY_BACKSPACE: {127},
	sidekickv1.Key_KEY_UP:        {27, 91, 65},
	sidekickv1.Key_KEY_DOWN:      {27, 91, 66},
	sidekickv1.Key_KEY_RIGHT:     {27, 91, 67},
	sidekickv1.Key_KEY_LEFT:      {27, 91, 68},
	sidekickv1.Key_KEY_CTRL_C:    {3},
	sidekickv1.Key_KEY_CTRL_D:    {4},
}

// Keys sends allowlisted special keys to the session's focused pane. Keys are
// written one invocation at a time with a short pause between them, mirroring
// the tmux backend's navigation-then-Enter pacing so TUIs can process cursor
// movement before evaluating Enter.
func (z *Zellij) Keys(ctx context.Context, id string, keys []sidekickv1.Key) error {
	for i, k := range keys {
		bs, ok := zellijKeyBytes[k]
		if !ok {
			return fmt.Errorf("%w: %v", ErrInvalidKey, k)
		}
		if i > 0 {
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-time.After(30 * time.Millisecond):
			}
		}
		if err := z.writeBytes(ctx, id, bs...); err != nil {
			return err
		}
	}
	return nil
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
