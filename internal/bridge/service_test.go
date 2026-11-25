package bridge

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
)

type fakeMux struct {
	sessions map[string]mux.Session
	startErr error
}

func (f *fakeMux) Name() string { return "tmux" }
func (f *fakeMux) List(_ context.Context) ([]mux.Session, error) {
	var out []mux.Session
	for _, s := range f.sessions {
		out = append(out, s)
	}
	return out, nil
}
func (f *fakeMux) Start(_ context.Context, spec mux.StartSpec) (mux.Session, error) {
	if f.startErr != nil {
		return mux.Session{}, f.startErr
	}
	s := mux.Session{ID: spec.SID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX}
	if f.sessions == nil {
		f.sessions = map[string]mux.Session{}
	}
	f.sessions[spec.SID] = s
	return s, nil
}
func (f *fakeMux) Capture(_ context.Context, id string, _ int) (mux.ScreenCapture, error) {
	if _, ok := f.sessions[id]; !ok {
		return mux.ScreenCapture{}, mux.ErrNotFound
	}
	return mux.ScreenCapture{ANSI: []byte("ok")}, nil
}
func (f *fakeMux) Input(_ context.Context, id, _ string, _, _ bool) error {
	if _, ok := f.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	return nil
}
func (f *fakeMux) Keys(_ context.Context, id string, _ []sidekickv1.Key) error {
	if _, ok := f.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	return nil
}
func (f *fakeMux) Stop(_ context.Context, id string) error {
	delete(f.sessions, id)
	return nil
}

func TestWorkspaceForbiddenAndAudit(t *testing.T) {
	tmp := t.TempDir()
	allowed := filepath.Join(tmp, "allowed")
	outside := filepath.Join(tmp, "outside")
	if err := os.MkdirAll(allowed, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	auditPath := filepath.Join(tmp, "audit.jsonl")

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{allowed}
	cfg.AuditLog = auditPath
	cfg.StateDir = filepath.Join(tmp, "state")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.Tmux = &fakeMux{}
	svc.Zellij = nil

	_, err = svc.StartSession(context.Background(), "dev-1", "codex", outside, "", "")
	var be *Error
	if !errors.As(err, &be) || be.Code != sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN {
		t.Fatalf("expected FORBIDDEN, got %v", err)
	}
	data, err := os.ReadFile(auditPath)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), `"allowed":false`) {
		t.Fatalf("expected denied audit record, got %s", string(data))
	}
}

func TestSocketServerStatusAndList(t *testing.T) {
	tmp := t.TempDir()
	cfg := config.DefaultBridgeConfig()
	cfg.StateDir = filepath.Join(tmp, "state")
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.Tmux = &fakeMux{
		sessions: map[string]mux.Session{
			"codex 59bb842411d": {ID: "codex 59bb842411d", Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
	}
	svc.Zellij = nil

	sock := filepath.Join(tmp, "bridge.sock")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	srv := NewSocketServer(svc, sock, nil, cancel)
	errCh := make(chan error, 1)
	go func() {
		errCh <- srv.ListenAndServe(ctx)
	}()

	var resp ControlResponse
	for i := 0; i < 40; i++ {
		resp, err = CallSocket(sock, ControlRequest{Cmd: "sessions"})
		if err == nil {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if err != nil {
		t.Fatalf("CallSocket failed: %v", err)
	}
	if !resp.OK || len(resp.Sessions) != 1 || resp.Sessions[0].Id != "codex 59bb842411d" {
		t.Fatalf("unexpected response: %+v", resp)
	}
	cancel()
	if err := <-errCh; err != nil {
		t.Fatalf("ListenAndServe err: %v", err)
	}
}
