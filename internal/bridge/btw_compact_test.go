package bridge

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

type fakeBtwCompactRPCSess struct {
	fakeRuntimePagedSess
	cfg          *sidekickv1.SessionConfig
	compactCalls []string
}

func (s *fakeBtwCompactRPCSess) Config() *sidekickv1.SessionConfig {
	return s.cfg
}

func (s *fakeBtwCompactRPCSess) Compact(_ context.Context, instructions string) error {
	s.compactCalls = append(s.compactCalls, instructions)
	return nil
}

func TestServiceBtwQuerySupportsRpcAndPtyWithoutMutatingMainChat(t *testing.T) {
	ws := t.TempDir()
	stateDir := t.TempDir()
	dir := t.TempDir()

	fakeCli := filepath.Join(dir, "fake_btw_cli.py")
	script := `#!/usr/bin/env python3
import sys, json

prompt = sys.stdin.read()
print("ANSWER:" + prompt)
`
	if err := os.WriteFile(fakeCli, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"claude", "codex"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	mgr := runtime.NewManager(stateDir, nil)
	mgr.WithCommandFactory(func(ctx context.Context, _, cwd string, args []string, _ map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, "python3", append([]string{fakeCli}, args...)...)
		cmd.Dir = cwd
		return cmd, nil
	})
	svc.Runtime = mgr

	rpcSess := &fakeBtwCompactRPCSess{
		fakeRuntimePagedSess: fakeRuntimePagedSess{
			id:   "codex deadbeef r01",
			tool: "codex",
			cwd:  ws,
			conv: "conv-r01",
			msgs: []*sidekickv1.Message{
				{
					Seq:   1,
					Role:  sidekickv1.Role_ROLE_ASSISTANT,
					Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "主线程已启用限流"}}}},
				},
			},
		},
		cfg: &sidekickv1.SessionConfig{
			SessionId: "codex deadbeef r01",
			Model:     "gpt-5.4",
			IsRunning: true,
		},
	}
	mgr.RegisterForTest(rpcSess)

	resp, err := svc.BtwQuery(context.Background(), "phone-1", &sidekickv1.BtwQueryRequest{
		SessionId:    rpcSess.id,
		Question:     "这会影响旧版客户端吗？",
		QuoteAuthor:  "gpt-5.4",
		QuoteExcerpt: "主线程已启用限流",
		History: []*sidekickv1.BtwMessage{
			{Role: "user", Text: "之前问过一次"},
			{Role: "assistant", Text: "之前回答过一次"},
		},
	})
	if err != nil {
		t.Fatalf("BtwQuery rpc failed: %v", err)
	}
	if resp.GetTool() != "codex" || resp.GetModel() != "gpt-5.4" {
		t.Fatalf("unexpected BtwQuery meta: %+v", resp)
	}
	if !strings.Contains(resp.GetAnswer(), "Quoted excerpt (from gpt-5.4):") ||
		!strings.Contains(resp.GetAnswer(), "主线程已启用限流") ||
		!strings.Contains(resp.GetAnswer(), "之前问过一次") ||
		!strings.Contains(resp.GetAnswer(), "这会影响旧版客户端吗？") {
		t.Fatalf("unexpected BtwQuery answer: %s", resp.GetAnswer())
	}
	if len(rpcSess.msgs) != 1 || !rpcSess.cfg.GetIsRunning() {
		t.Fatalf("BtwQuery must not mutate main chat messages or running state")
	}

	// Non-RPC PTY session fallback via screen capture.
	ptySID := writeHandoverState(t, stateDir, "claude", ws)
	hm := &handoverMux{
		sessions: map[string]mux.Session{
			ptySID: {ID: ptySID, Tool: "claude", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
		screens: map[string]string{
			ptySID: "\x1b[32mclaude> running migration\x1b[0m\nDone table A",
		},
	}
	svc.Tmux = hm
	svc.Zellij = nil

	ptyResp, err := svc.BtwQuery(context.Background(), "phone-1", &sidekickv1.BtwQueryRequest{
		SessionId: ptySID,
		Question:  "表 A 迁完了吗？",
	})
	if err != nil {
		t.Fatalf("BtwQuery pty failed: %v", err)
	}
	if !strings.Contains(ptyResp.GetAnswer(), "Done table A") || strings.Contains(ptyResp.GetAnswer(), "\x1b[32m") {
		t.Fatalf("expected cleaned screen fallback in pty BtwQuery answer, got %s", ptyResp.GetAnswer())
	}
}

func TestFrameOrderKeyConcurrencyForBtwAndCompact(t *testing.T) {
	btwKey := frameOrderKey(&sidekickv1.Frame{
		Body: &sidekickv1.Frame_BtwQuery{BtwQuery: &sidekickv1.BtwQueryRequest{SessionId: "s-1", Question: "hi"}},
	})
	if btwKey != "" {
		t.Fatalf("expected Frame_BtwQuery order key to be empty (concurrent), got %q", btwKey)
	}

	compactKey := frameOrderKey(&sidekickv1.Frame{
		Body: &sidekickv1.Frame_CompactSession{CompactSession: &sidekickv1.CompactSessionRequest{SessionId: "s-1"}},
	})
	if compactKey != "sess\x00s-1" {
		t.Fatalf("expected Frame_CompactSession order key 'sess\\x00s-1', got %q", compactKey)
	}
}

func TestServiceCompactSessionValidationAndRouting(t *testing.T) {
	ws := t.TempDir()
	stateDir := t.TempDir()

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"codex", "claude"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	mgr := runtime.NewManager(stateDir, nil)
	svc.Runtime = mgr

	rpcSess := &fakeBtwCompactRPCSess{
		fakeRuntimePagedSess: fakeRuntimePagedSess{
			id:   "codex deadbeef c01",
			tool: "codex",
			cwd:  ws,
			conv: "conv-c01",
		},
		cfg: &sidekickv1.SessionConfig{
			SessionId: "codex deadbeef c01",
			IsRunning: true,
		},
	}
	mgr.RegisterForTest(rpcSess)

	_, err = svc.CompactSession(context.Background(), "phone-1", &sidekickv1.CompactSessionRequest{
		SessionId:    rpcSess.id,
		Instructions: "keep schema",
	})
	var be *Error
	if !errors.As(err, &be) || be.Code != sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE {
		t.Fatalf("expected ERROR_CODE_UNAVAILABLE when running, got %v", err)
	}

	rpcSess.cfg.IsRunning = false
	resp, err := svc.CompactSession(context.Background(), "phone-1", &sidekickv1.CompactSessionRequest{
		SessionId:    rpcSess.id,
		Instructions: "keep schema",
	})
	if err != nil || !resp.GetStarted() {
		t.Fatalf("CompactSession idle failed: resp=%+v err=%v", resp, err)
	}
	if len(rpcSess.compactCalls) != 1 || rpcSess.compactCalls[0] != "keep schema" {
		t.Fatalf("expected Compact called with 'keep schema', got %v", rpcSess.compactCalls)
	}

	// PTY fallback sends /compact via mux input.
	ptySID := writeHandoverState(t, stateDir, "claude", ws)
	hm := &handoverMux{
		sessions: map[string]mux.Session{
			ptySID: {ID: ptySID, Tool: "claude", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
	}
	svc.Tmux = hm
	svc.Zellij = nil

	ptyResp, err := svc.CompactSession(context.Background(), "phone-1", &sidekickv1.CompactSessionRequest{
		SessionId:    ptySID,
		Instructions: "only errors",
	})
	if err != nil || !ptyResp.GetStarted() {
		t.Fatalf("CompactSession pty failed: resp=%+v err=%v", ptyResp, err)
	}
	if got := hm.inputs[ptySID]; len(got) != 1 || got[0] != "/compact only errors" {
		t.Fatalf("expected mux input '/compact only errors', got %v", got)
	}
}
