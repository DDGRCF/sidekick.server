package mux

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"os/exec"
	"sort"
	"strconv"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

// Tmux implements Backend using the tmux CLI.
// When Socket is non-empty, commands run against `tmux -L <Socket> -f /dev/null`
// so tests never touch the user's live tmux server.
type Tmux struct {
	Binary string
	Socket string
}

// NewTmux creates a Tmux backend. Empty socket uses the default tmux server.
func NewTmux(socket string) *Tmux {
	return &Tmux{Binary: "tmux", Socket: socket}
}

// Name returns "tmux".
func (t *Tmux) Name() string {
	return "tmux"
}

func (t *Tmux) bin() string {
	if t.Binary != "" {
		return t.Binary
	}
	return "tmux"
}

func (t *Tmux) baseArgs() []string {
	if t.Socket != "" {
		return []string{"-L", t.Socket, "-f", "/dev/null"}
	}
	return nil
}

func (t *Tmux) run(ctx context.Context, stdin []byte, args ...string) ([]byte, []byte, error) {
	full := append(t.baseArgs(), args...)
	cmd := exec.CommandContext(ctx, t.bin(), full...)
	if stdin != nil {
		cmd.Stdin = bytes.NewReader(stdin)
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	return stdout.Bytes(), stderr.Bytes(), err
}

// exactTarget prefixes the session name with "=" so tmux never prefix-matches
// another session sharing the same tool+cwd prefix.
func exactTarget(id string) string {
	return "=" + id
}

func isNoServerErr(stderr []byte) bool {
	s := strings.ToLower(string(stderr))
	return strings.Contains(s, "no server running") ||
		strings.Contains(s, "no such file or directory") ||
		strings.Contains(s, "error connecting to")
}

func isMissingSessionErr(stderr []byte) bool {
	s := strings.ToLower(string(stderr))
	return strings.Contains(s, "can't find session") ||
		strings.Contains(s, "session not found") ||
		isNoServerErr(stderr)
}

// List lists active sidekick tmux sessions.
func (t *Tmux) List(ctx context.Context) ([]Session, error) {
	out, stderr, err := t.run(ctx, nil, "list-sessions", "-F", "#{session_name}\t#{session_attached}\t#{session_activity}\t#{session_windows}")
	if err != nil {
		if isNoServerErr(stderr) {
			return nil, nil
		}
		return nil, fmt.Errorf("tmux list-sessions: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	type paneInfo struct {
		id   string
		pid  int
		cwd  string
		dead bool
	}
	panesBySession := make(map[string]paneInfo)
	if paneOut, _, paneErr := t.run(ctx, nil, "list-panes", "-a", "-F", "#{session_name}\t#{pane_id}\t#{pane_pid}\t#{pane_current_path}\t#{pane_dead}"); paneErr == nil {
		for _, pl := range strings.Split(strings.TrimSpace(string(paneOut)), "\n") {
			if pl == "" {
				continue
			}
			pCols := strings.Split(pl, "\t")
			if len(pCols) < 2 {
				continue
			}
			sname := pCols[0]
			if _, exists := panesBySession[sname]; exists {
				continue
			}
			pid := 0
			if len(pCols) >= 3 {
				pid, _ = strconv.Atoi(strings.TrimSpace(pCols[2]))
			}
			cwd := ""
			if len(pCols) >= 4 {
				cwd = strings.TrimSpace(pCols[3])
			}
			// pane_dead is only meaningful with remain-on-exit, which is exactly
			// the case where a killed agent leaves an attachable empty pane.
			dead := len(pCols) >= 5 && strings.TrimSpace(pCols[4]) == "1"
			panesBySession[sname] = paneInfo{id: strings.TrimSpace(pCols[1]), pid: pid, cwd: cwd, dead: dead}
		}
	}

	var sessions []Session
	for _, line := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		if line == "" {
			continue
		}
		cols := strings.Split(line, "\t")
		if len(cols) < 4 {
			continue
		}
		name := cols[0]
		parsed, ok := sid.Parse(name)
		if !ok {
			continue
		}
		attached, _ := strconv.Atoi(cols[1])
		activitySec, _ := strconv.ParseInt(cols[2], 10, 64)
		windows, _ := strconv.Atoi(cols[3])

		pi := panesBySession[name]
		sessions = append(sessions, Session{
			ID:                 name,
			Tool:               parsed.Tool,
			Cwd:                pi.cwd,
			InstanceID:         parsed.InstanceID,
			AttachedLocally:    attached > 0,
			AttachedCount:      attached,
			LastActivityUnixMs: activitySec * 1000,
			Windows:            windows,
			PaneID:             pi.id,
			PanePID:            pi.pid,
			Dead:               pi.dead,
			Backend:            sidekickv1.Backend_BACKEND_TMUX,
		})
	}
	return sessions, nil
}

// Start creates a new detached tmux session.
func (t *Tmux) Start(ctx context.Context, spec StartSpec) (Session, error) {
	if spec.SID == "" || spec.Cwd == "" || len(spec.Cmd) == 0 {
		return Session{}, errors.New("invalid start spec")
	}
	args := []string{"new-session", "-d", "-s", spec.SID, "-c", spec.Cwd}
	if spec.Cols > 0 && spec.Rows > 0 {
		args = append(args, "-x", strconv.FormatUint(uint64(spec.Cols), 10), "-y", strconv.FormatUint(uint64(spec.Rows), 10))
	}

	envKeys := make([]string, 0, len(spec.Env))
	for k := range spec.Env {
		envKeys = append(envKeys, k)
	}
	sort.Strings(envKeys)
	var unsetArgs []string
	for _, k := range envKeys {
		v := spec.Env[k]
		if v == nil {
			unsetArgs = append(unsetArgs, "-u", k)
		} else {
			args = append(args, "-e", k+"="+*v)
		}
	}
	if len(unsetArgs) > 0 {
		args = append(args, "env")
		args = append(args, unsetArgs...)
	}
	args = append(args, spec.Cmd...)

	if _, stderr, err := t.run(ctx, nil, args...); err != nil {
		return Session{}, fmt.Errorf("tmux new-session: %w: %s", err, strings.TrimSpace(string(stderr)))
	}

	target := exactTarget(spec.SID)
	_, _, _ = t.run(ctx, nil, "set-option", "-t", target, "status", "off")
	_, _, _ = t.run(ctx, nil, "set-option", "-t", target, "detach-on-destroy", "on")
	_, _, _ = t.run(ctx, nil, "set-option", "-t", target, "mouse", "on")

	sessions, err := t.List(ctx)
	if err != nil {
		return Session{}, err
	}
	for _, s := range sessions {
		if s.ID == spec.SID {
			return s, nil
		}
	}
	parsed, _ := sid.Parse(spec.SID)
	return Session{
		ID:         spec.SID,
		Tool:       parsed.Tool,
		InstanceID: parsed.InstanceID,
		Backend:    sidekickv1.Backend_BACKEND_TMUX,
	}, nil
}

// Capture captures the session's first pane including ANSI SGR sequences.
func (t *Tmux) Capture(ctx context.Context, id string, lines int) (ScreenCapture, error) {
	paneID, err := t.firstPaneID(ctx, id)
	if err != nil {
		return ScreenCapture{}, err
	}
	return t.CapturePane(ctx, paneID, lines, true)
}

// CapturePane captures a known paneID directly without re-querying session panes.
func (t *Tmux) CapturePane(ctx context.Context, paneID string, lines int, includeSize bool) (ScreenCapture, error) {
	if lines <= 0 {
		lines = 2000
	}
	ansi, stderr, err := t.run(ctx, nil, "capture-pane", "-p", "-t", paneID, "-S", fmt.Sprintf("-%d", lines), "-E", "-", "-e")
	if err != nil {
		if isMissingSessionErr(stderr) {
			return ScreenCapture{}, ErrNotFound
		}
		return ScreenCapture{}, fmt.Errorf("tmux capture-pane: %w: %s", err, strings.TrimSpace(string(stderr)))
	}

	var sc ScreenCapture
	sc.ANSI = ansi
	if !includeSize {
		return sc, nil
	}

	metaOut, _, metaErr := t.run(ctx, nil, "display-message", "-p", "-t", paneID, "#{pane_width}\t#{pane_height}\t#{cursor_y}\t#{cursor_x}")
	if metaErr == nil {
		cols := strings.Split(strings.TrimSpace(string(metaOut)), "\t")
		if len(cols) >= 4 {
			if v, err := strconv.ParseUint(cols[0], 10, 32); err == nil {
				sc.Cols = uint32(v)
			}
			if v, err := strconv.ParseUint(cols[1], 10, 32); err == nil {
				sc.Rows = uint32(v)
			}
			if v, err := strconv.ParseUint(cols[2], 10, 32); err == nil {
				sc.CursorRow = uint32(v)
			}
			if v, err := strconv.ParseUint(cols[3], 10, 32); err == nil {
				sc.CursorCol = uint32(v)
			}
		}
	}
	return sc, nil
}

func (t *Tmux) firstPaneID(ctx context.Context, id string) (string, error) {
	target := exactTarget(id)
	out, stderr, err := t.run(ctx, nil, "list-panes", "-t", target, "-F", "#{pane_id}")
	if err != nil {
		if isMissingSessionErr(stderr) {
			return "", ErrNotFound
		}
		return "", fmt.Errorf("tmux list-panes: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	for _, line := range strings.Split(strings.TrimSpace(string(out)), "\n") {
		line = strings.TrimSpace(line)
		if line != "" {
			return line, nil
		}
	}
	return "", ErrNotFound
}

// Input pastes text and optionally sends Enter to the session's first pane.
func (t *Tmux) Input(ctx context.Context, id, text string, submit, muxFocus bool) error {
	paneID, err := t.firstPaneID(ctx, id)
	if err != nil {
		return err
	}
	if muxFocus {
		if _, stderr, err := t.run(ctx, nil, "send-keys", "-t", paneID, "Escape", "[", "I"); err != nil {
			if isMissingSessionErr(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("tmux send-keys focus: %w: %s", err, strings.TrimSpace(string(stderr)))
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(50 * time.Millisecond):
		}
	}

	if text != "" {
		bufName := "sidekick-" + strings.TrimPrefix(paneID, "%")
		if _, stderr, err := t.run(ctx, []byte(text), "load-buffer", "-b", bufName, "-"); err != nil {
			return fmt.Errorf("tmux load-buffer: %w: %s", err, strings.TrimSpace(string(stderr)))
		}
		if _, stderr, err := t.run(ctx, nil, "paste-buffer", "-b", bufName, "-d", "-r", "-t", paneID); err != nil {
			if isMissingSessionErr(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("tmux paste-buffer: %w: %s", err, strings.TrimSpace(string(stderr)))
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
		if _, stderr, err := t.run(ctx, nil, "send-keys", "-t", paneID, "Enter"); err != nil {
			if isMissingSessionErr(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("tmux send-keys submit: %w: %s", err, strings.TrimSpace(string(stderr)))
		}
	}
	return nil
}

var tmuxKeyMap = map[sidekickv1.Key]string{
	sidekickv1.Key_KEY_ENTER:     "Enter",
	sidekickv1.Key_KEY_ESCAPE:    "Escape",
	sidekickv1.Key_KEY_TAB:       "Tab",
	sidekickv1.Key_KEY_SHIFT_TAB: "BTab",
	sidekickv1.Key_KEY_BACKSPACE: "BSpace",
	sidekickv1.Key_KEY_UP:        "Up",
	sidekickv1.Key_KEY_DOWN:      "Down",
	sidekickv1.Key_KEY_LEFT:      "Left",
	sidekickv1.Key_KEY_RIGHT:     "Right",
	sidekickv1.Key_KEY_CTRL_C:    "C-c",
	sidekickv1.Key_KEY_CTRL_D:    "C-d",
}

// Keys sends allowlisted special keys to the session's first pane.
func (t *Tmux) Keys(ctx context.Context, id string, keys []sidekickv1.Key) error {
	if len(keys) == 0 {
		return nil
	}
	mapped := make([]string, 0, len(keys))
	for _, k := range keys {
		name, ok := tmuxKeyMap[k]
		if !ok {
			return fmt.Errorf("%w: %v", ErrInvalidKey, k)
		}
		mapped = append(mapped, name)
	}
	paneID, err := t.firstPaneID(ctx, id)
	if err != nil {
		return err
	}
	// When sending navigation keys followed by Enter (e.g. Down, Down, Enter in a
	// TUI dialog), pause briefly before Enter so the TUI processes cursor movement first.
	if len(keys) > 1 && keys[len(keys)-1] == sidekickv1.Key_KEY_ENTER {
		navArgs := append([]string{"send-keys", "-t", paneID}, mapped[:len(mapped)-1]...)
		if _, stderr, err := t.run(ctx, nil, navArgs...); err != nil {
			if isMissingSessionErr(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("tmux send-keys: %w: %s", err, strings.TrimSpace(string(stderr)))
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(30 * time.Millisecond):
		}
		if _, stderr, err := t.run(ctx, nil, "send-keys", "-t", paneID, "Enter"); err != nil {
			if isMissingSessionErr(stderr) {
				return ErrNotFound
			}
			return fmt.Errorf("tmux send-keys: %w: %s", err, strings.TrimSpace(string(stderr)))
		}
		return nil
	}
	args := append([]string{"send-keys", "-t", paneID}, mapped...)
	if _, stderr, err := t.run(ctx, nil, args...); err != nil {
		if isMissingSessionErr(stderr) {
			return ErrNotFound
		}
		return fmt.Errorf("tmux send-keys: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return nil
}

// BinaryPath returns the resolved tmux binary path.
func (t *Tmux) BinaryPath() string {
	return t.bin()
}

// AttachArgs returns arguments to attach a PTY client to session id.
func (t *Tmux) AttachArgs(id string) []string {
	return append(t.baseArgs(), "attach-session", "-t", exactTarget(id))
}

// EnableMouse ensures SGR mouse-wheel scrolling works on mobile PTY clients even when the
// user's global tmux.conf leaves mouse mode off. Scoped strictly to the target session.
func (t *Tmux) EnableMouse(ctx context.Context, id string) {
	_, _, _ = t.run(ctx, nil, "set-option", "-t", exactTarget(id), "mouse", "on")
}

// PaneInfo queries the session's active pane width, height, and total attached client count.
func (t *Tmux) PaneInfo(ctx context.Context, id string) (cols, rows uint32, attachedClients int, err error) {
	target := exactTarget(id)
	out, stderr, rerr := t.run(ctx, nil, "display-message", "-p", "-t", target, "#{pane_width}\t#{pane_height}\t#{session_attached}")
	if rerr != nil {
		if isMissingSessionErr(stderr) {
			return 0, 0, 0, ErrNotFound
		}
		return 0, 0, 0, fmt.Errorf("tmux display-message: %w: %s", rerr, strings.TrimSpace(string(stderr)))
	}
	parts := strings.Split(strings.TrimSpace(string(out)), "\t")
	if len(parts) >= 2 {
		if v, perr := strconv.ParseUint(strings.TrimSpace(parts[0]), 10, 32); perr == nil {
			cols = uint32(v)
		}
		if v, perr := strconv.ParseUint(strings.TrimSpace(parts[1]), 10, 32); perr == nil {
			rows = uint32(v)
		}
	}
	if len(parts) >= 3 {
		attachedClients, _ = strconv.Atoi(strings.TrimSpace(parts[2]))
	}
	return cols, rows, attachedClients, nil
}

// ResizeWindow resizes the session's active window to cols x rows.
func (t *Tmux) ResizeWindow(ctx context.Context, id string, cols, rows uint32) error {
	target := exactTarget(id)
	if _, stderr, err := t.run(ctx, nil, "resize-window", "-t", target, "-x", strconv.FormatUint(uint64(cols), 10), "-y", strconv.FormatUint(uint64(rows), 10)); err != nil {
		if isMissingSessionErr(stderr) {
			return ErrNotFound
		}
		return fmt.Errorf("tmux resize-window: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return nil
}

// RefreshClient asks tmux to force a full screen redraw for clients attached to session id.
func (t *Tmux) RefreshClient(ctx context.Context, id string) error {
	target := exactTarget(id)
	if _, stderr, err := t.run(ctx, nil, "refresh-client", "-t", target); err != nil {
		if isMissingSessionErr(stderr) {
			return ErrNotFound
		}
		return fmt.Errorf("tmux refresh-client: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return nil
}

// Stop kills the tmux session.
func (t *Tmux) Stop(ctx context.Context, id string) error {
	target := exactTarget(id)
	if _, stderr, err := t.run(ctx, nil, "kill-session", "-t", target); err != nil {
		if isMissingSessionErr(stderr) {
			return ErrNotFound
		}
		return fmt.Errorf("tmux kill-session: %w: %s", err, strings.TrimSpace(string(stderr)))
	}
	return nil
}
