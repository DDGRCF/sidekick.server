package bridge

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

type handoverMux struct {
	sessions map[string]mux.Session
	screens  map[string]string
	inputs   map[string][]string
}

func (m *handoverMux) Name() string { return "tmux" }

func (m *handoverMux) List(_ context.Context) ([]mux.Session, error) {
	var out []mux.Session
	for _, s := range m.sessions {
		out = append(out, s)
	}
	return out, nil
}

func (m *handoverMux) Start(_ context.Context, spec mux.StartSpec) (mux.Session, error) {
	s := mux.Session{ID: spec.SID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX}
	if m.sessions == nil {
		m.sessions = map[string]mux.Session{}
	}
	m.sessions[spec.SID] = s
	return s, nil
}

func (m *handoverMux) Capture(_ context.Context, id string, _ int) (mux.ScreenCapture, error) {
	if _, ok := m.sessions[id]; !ok {
		return mux.ScreenCapture{}, mux.ErrNotFound
	}
	return mux.ScreenCapture{ANSI: []byte(m.screens[id]), Cols: 80, Rows: 24}, nil
}

func (m *handoverMux) Input(_ context.Context, id, text string, _, _ bool) error {
	if _, ok := m.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	if m.inputs == nil {
		m.inputs = map[string][]string{}
	}
	m.inputs[id] = append(m.inputs[id], text)
	return nil
}

func (m *handoverMux) Keys(_ context.Context, _ string, _ []sidekickv1.Key) error { return nil }
func (m *handoverMux) Stop(_ context.Context, id string) error {
	delete(m.sessions, id)
	return nil
}

func writeHandoverState(t *testing.T, stateDir, tool, cwd string) string {
	t.Helper()
	key, err := sid.SID(tool, cwd, "")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(map[string]string{"tool": tool, "cwd": cwd})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(stateDir, key+".json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	return key
}

func TestHandoverToExistingLiveSession(t *testing.T) {
	ws := t.TempDir()
	stateDir := t.TempDir()
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"claude", "codex"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}

	srcSID := writeHandoverState(t, stateDir, "claude", ws)
	dstSID := writeHandoverState(t, stateDir, "codex", ws)

	hm := &handoverMux{
		sessions: map[string]mux.Session{
			srcSID: {ID: srcSID, Tool: "claude", Backend: sidekickv1.Backend_BACKEND_TMUX},
			dstSID: {ID: dstSID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
		screens: map[string]string{
			srcSID: "\x1b[32mclaude> finished auth middleware\x1b[0m\nNext: run integration suite",
		},
	}
	svc.Tmux = hm
	svc.Zellij = nil

	resp, err := svc.HandoverSession(context.Background(), "phone-1", &sidekickv1.HandoverSessionRequest{
		SourceSessionId: srcSID,
		TargetTool:      "codex",
		TargetSessionId: dstSID,
		HandoverNote:    "请接手修复 Go 单测并提交验证报告",
		IncludeContext:  true,
	})
	if err != nil {
		t.Fatalf("HandoverSession failed: %v", err)
	}
	if resp.GetTargetSession().GetId() != dstSID || resp.GetTargetSession().GetTool() != "codex" {
		t.Fatalf("unexpected target session: %+v", resp.GetTargetSession())
	}
	injected := hm.inputs[dstSID]
	if len(injected) != 1 {
		t.Fatalf("expected 1 injected input on target session, got %d", len(injected))
	}
	got := injected[0]
	for _, want := range []string{
		"source_agent: claude",
		"source_session_id: " + srcSID,
		"target_agent: codex",
		"target_session_id: " + dstSID,
		"workspace: " + ws,
		"reference_file: @" + filepath.Join(stateDir, "agent-references"),
		"请接手修复 Go 单测并提交验证报告",
		"finished auth middleware",
	} {
		if !strings.Contains(got, want) {
			t.Fatalf("expected %q in prompt, got %q", want, got)
		}
	}
	refs, _ := filepath.Glob(filepath.Join(stateDir, "agent-references", "*.md"))
	if len(refs) == 0 {
		t.Fatalf("expected agent-references/*.md file in %s", stateDir)
	}
	if strings.Contains(got, "\x1b[32m") {
		t.Fatalf("expected ANSI-stripped context in prompt, got %q", got)
	}

	// Default mode (IncludeContext=false): only essential source/target metadata + user note, no recent context dump.
	_, err = svc.HandoverSession(context.Background(), "phone-1", &sidekickv1.HandoverSessionRequest{
		SourceSessionId: srcSID,
		TargetTool:      "codex",
		TargetSessionId: dstSID,
		HandoverNote:    "仅交接必要信息给目标 Agent",
		IncludeContext:  false,
	})
	if err != nil {
		t.Fatalf("HandoverSession (no context) failed: %v", err)
	}
	minimal := hm.inputs[dstSID][1]
	for _, want := range []string{"source_agent: claude", "source_session_id: " + srcSID, "仅交接必要信息给目标 Agent"} {
		if !strings.Contains(minimal, want) {
			t.Fatalf("expected %q in minimal handover prompt, got %q", want, minimal)
		}
	}
	if strings.Contains(minimal, "finished auth middleware") || strings.Contains(minimal, "## Recent Context") {
		t.Fatalf("did not expect recent context when IncludeContext=false, got %q", minimal)
	}
}

func TestHandoverRejectsSelfAndOutsideWorkspace(t *testing.T) {
	wsAllowed := t.TempDir()
	wsOutside := t.TempDir()
	stateDir := t.TempDir()
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{wsAllowed}
	cfg.Tools = []string{"claude", "codex"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	sidAllowed := writeHandoverState(t, stateDir, "claude", wsAllowed)
	sidOutside := writeHandoverState(t, stateDir, "codex", wsOutside)
	svc.Tmux = &handoverMux{
		sessions: map[string]mux.Session{
			sidAllowed: {ID: sidAllowed, Tool: "claude"},
			sidOutside: {ID: sidOutside, Tool: "codex"},
		},
	}
	svc.Zellij = nil

	_, err = svc.HandoverSession(context.Background(), "phone-1", &sidekickv1.HandoverSessionRequest{
		SourceSessionId: sidAllowed,
		TargetSessionId: sidAllowed,
		HandoverNote:    "self loop",
	})
	var be *Error
	if !errors.As(err, &be) || be.Code != sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT {
		t.Fatalf("expected INVALID_ARGUMENT on self-handover, got %v", err)
	}

	_, err = svc.HandoverSession(context.Background(), "phone-1", &sidekickv1.HandoverSessionRequest{
		SourceSessionId: sidAllowed,
		TargetTool:      "codex",
		TargetSessionId: sidOutside,
		HandoverNote:    "escape",
	})
	if !errors.As(err, &be) || be.Code != sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN {
		t.Fatalf("expected FORBIDDEN for outside target workspace, got %v", err)
	}
}
