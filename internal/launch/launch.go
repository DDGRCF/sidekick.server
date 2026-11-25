// Package launch invokes sidekick.nvim's headless remote.lua helper to resolve
// user-customized tool commands, environments, and session state persistence.
package launch

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"path/filepath"
	"time"
)

const defaultTimeout = 3 * time.Second

// Spec is the parsed output of `sk/cli/remote.lua`.
type Spec struct {
	Cmd          []string
	Env          map[string]*string
	MuxFocus     bool
	SID          string
	Cwd          string
	InstanceID   string
	Conversation *Conversation
}

// Conversation mirrors the conversation object returned by remote.lua.
type Conversation struct {
	ID        string         `json:"id"`
	Provider  string         `json:"provider"`
	Resumable bool           `json:"resumable"`
	Data      map[string]any `json:"data,omitempty"`
}

// Launcher runs `nvim --headless` against a sidekick.nvim checkout.
type Launcher struct {
	NvimBin  string
	RepoPath string
	StateDir string
	Timeout  time.Duration
}

// New creates a Launcher using repoPath as the sidekick.nvim runtimepath.
func New(repoPath, stateDir string) *Launcher {
	return &Launcher{
		NvimBin:  "nvim",
		RepoPath: repoPath,
		StateDir: stateDir,
		Timeout:  defaultTimeout,
	}
}

func (l *Launcher) nvimBin() string {
	if l.NvimBin != "" {
		return l.NvimBin
	}
	return "nvim"
}

func (l *Launcher) timeout() time.Duration {
	if l.Timeout > 0 {
		return l.Timeout
	}
	return defaultTimeout
}

type rawOutput struct {
	Cmd          []string       `json:"cmd"`
	Env          map[string]any `json:"env"`
	MuxFocus     bool           `json:"mux_focus"`
	SID          string         `json:"sid"`
	Cwd          string         `json:"cwd"`
	InstanceID   string         `json:"instance_id"`
	Conversation *Conversation  `json:"conversation"`
}

// Prepare resolves the final command, environment, and SID via nvim -l sk/cli/remote.lua
// and persists the session state file.
func (l *Launcher) Prepare(ctx context.Context, tool, cwd, resumeConvID, instanceID string) (Spec, error) {
	if l.RepoPath == "" {
		return Spec{}, errors.New("nvim_repo path is not configured")
	}
	if tool == "" || cwd == "" {
		return Spec{}, errors.New("tool and cwd are required")
	}

	script := filepath.Join(l.RepoPath, "sk", "cli", "remote.lua")
	args := []string{
		"--headless", "-u", "NONE",
		"--cmd", "set rtp^=" + l.RepoPath,
		"-l", script,
		tool, cwd,
	}
	if resumeConvID != "" {
		args = append(args, "--resume", resumeConvID)
	}
	if instanceID != "" {
		args = append(args, "--instance", instanceID)
	}

	cctx, cancel := context.WithTimeout(ctx, l.timeout())
	defer cancel()

	cmd := exec.CommandContext(cctx, l.nvimBin(), args...)
	if l.StateDir != "" {
		// remote.lua writes to stdpath("state")/sidekick; if StateDir ends in /nvim/sidekick
		// we cannot trivially reverse it, so only override XDG_STATE_HOME when passed via env in tests.
		_ = l.StateDir
	}
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return Spec{}, fmt.Errorf("nvim launch helper failed: %w: %s", err, bytes.TrimSpace(stderr.Bytes()))
	}

	var raw rawOutput
	if err := json.Unmarshal(bytes.TrimSpace(stdout.Bytes()), &raw); err != nil {
		return Spec{}, fmt.Errorf("decode remote.lua output: %w (stdout=%q)", err, stdout.String())
	}
	if raw.SID == "" || len(raw.Cmd) == 0 {
		return Spec{}, fmt.Errorf("incomplete remote.lua output: %+v", raw)
	}

	env := make(map[string]*string, len(raw.Env))
	for k, v := range raw.Env {
		switch tv := v.(type) {
		case bool:
			if !tv {
				env[k] = nil
			}
		case string:
			s := tv
			env[k] = &s
		}
	}

	return Spec{
		Cmd:          raw.Cmd,
		Env:          env,
		MuxFocus:     raw.MuxFocus,
		SID:          raw.SID,
		Cwd:          raw.Cwd,
		InstanceID:   raw.InstanceID,
		Conversation: raw.Conversation,
	}, nil
}

// Cleanup removes a previously written state file via `remote.lua --cleanup <sid>`.
func (l *Launcher) Cleanup(ctx context.Context, sid string) error {
	if l.RepoPath == "" || sid == "" {
		return nil
	}
	script := filepath.Join(l.RepoPath, "sk", "cli", "remote.lua")
	cctx, cancel := context.WithTimeout(ctx, l.timeout())
	defer cancel()

	cmd := exec.CommandContext(cctx, l.nvimBin(),
		"--headless", "-u", "NONE",
		"--cmd", "set rtp^="+l.RepoPath,
		"-l", script,
		"--cleanup", sid,
	)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("nvim cleanup failed: %w: %s", err, bytes.TrimSpace(stderr.Bytes()))
	}
	return nil
}
