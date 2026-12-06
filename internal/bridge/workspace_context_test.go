package bridge

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

func TestParseGitPorcelainAndNumstat(t *testing.T) {
	raw := append([]byte("## main...origin/main\x00 M lua/init.lua\x00?? new.go\x00"), []byte("R  dst.kt\x00src.kt\x00")...)
	branch, files := parseGitPorcelainZ(raw)
	if branch != "main" {
		t.Fatalf("branch = %q, want main", branch)
	}
	if len(files) != 3 || files[0].Path != "lua/init.lua" || files[1].Status != "??" || files[2].Path != "dst.kt" {
		t.Fatalf("unexpected files: %+v", files)
	}
	ns := map[string][2]int32{}
	parseGitNumstat([]byte("12\t3\tlua/init.lua\n-\t-\tbin.dat\n"), ns)
	if ns["lua/init.lua"] != [2]int32{12, 3} {
		t.Fatalf("unexpected numstat: %+v", ns)
	}
}

func TestGetWorkspaceContextAndOpenInNvim(t *testing.T) {
	ws := t.TempDir()
	stateDir := t.TempDir()
	if err := exec.Command("git", "-C", ws, "init", "-b", "feat-test").Run(); err != nil {
		t.Skipf("git init unavailable: %v", err)
	}
	_ = exec.Command("git", "-C", ws, "config", "user.email", "t@example.com").Run()
	_ = exec.Command("git", "-C", ws, "config", "user.name", "Tester").Run()
	f := filepath.Join(ws, "hello.txt")
	_ = os.WriteFile(f, []byte("one\n"), 0o600)
	_ = exec.Command("git", "-C", ws, "add", "hello.txt").Run()
	_ = exec.Command("git", "-C", ws, "commit", "-m", "init").Run()
	_ = os.WriteFile(f, []byte("one\ntwo\n"), 0o600)
	_ = os.WriteFile(filepath.Join(ws, "new_file.lua"), []byte("local M = {}\nreturn 42\n"), 0o600)

	fakeSock := filepath.Join(t.TempDir(), "nvim.123.0")
	_ = os.WriteFile(fakeSock, nil, 0o600)
	srvs, _ := json.Marshal(map[string]state.NvimServerRecord{
		fakeSock: {Server: fakeSock, Cwd: ws, PID: os.Getpid(), UpdatedAt: 100},
	})
	_ = os.WriteFile(filepath.Join(stateDir, "nvim-servers.json"), srvs, 0o600)

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(t.TempDir(), "audit.jsonl")
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.probeNvimFn = func(_ context.Context, srv, cwd string) (*nvimSnapshotPayload, error) {
		p := &nvimSnapshotPayload{
			Server:      srv,
			Cwd:         cwd,
			File:        "hello.txt",
			Line:        2,
			Col:         1,
			OpenBuffers: []string{"hello.txt"},
		}
		p.Diagnostics = append(p.Diagnostics, struct {
			File     string `json:"file"`
			Line     uint32 `json:"line"`
			Col      uint32 `json:"col"`
			Severity string `json:"severity"`
			Message  string `json:"message"`
			Source   string `json:"source"`
		}{File: "hello.txt", Line: 2, Col: 1, Severity: "error", Message: "err msg", Source: "lsp"})
		return p, nil
	}
	var openedPayload nvimOpenPayload
	svc.openNvimFn = func(_ context.Context, _ string, payload nvimOpenPayload) error {
		openedPayload = payload
		return nil
	}

	wc, err := svc.GetWorkspaceContext(context.Background(), &sidekickv1.GetWorkspaceContextRequest{
		Cwd:         ws,
		IncludeDiff: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if wc.GitBranch != "feat-test" || len(wc.ChangedFiles) != 2 {
		t.Fatalf("unexpected git workspace context: %+v", wc)
	}
	var sawTracked, sawUntracked bool
	for _, cf := range wc.ChangedFiles {
		if cf.Path == "hello.txt" && cf.Added == 1 {
			sawTracked = true
		}
		if cf.Path == "new_file.lua" && cf.Status == "??" && cf.Added == 2 {
			sawUntracked = true
		}
	}
	if !sawTracked || !sawUntracked {
		t.Fatalf("expected tracked + untracked file stats, got %+v", wc.ChangedFiles)
	}
	if !wc.NvimConnected || wc.NvimFile != "hello.txt" || len(wc.Diagnostics) != 1 ||
		!strings.Contains(wc.GitDiff, "+two") || !strings.Contains(wc.GitDiff, "diff --git a/new_file.lua b/new_file.lua") ||
		!strings.Contains(wc.GitDiff, "+return 42") {
		t.Fatalf("unexpected nvim/diff context: %+v", wc)
	}

	res, err := svc.OpenInNvim(context.Background(), "phone-1", &sidekickv1.OpenInNvimRequest{
		Tool:           "codex",
		Cwd:            ws,
		ConversationId: "thr-999",
	})
	if err != nil {
		t.Fatal(err)
	}
	if !res.Opened || openedPayload.ConversationID != "thr-999" || !strings.Contains(res.ResumeCommand, `codex resume "thr-999"`) {
		t.Fatalf("unexpected OpenInNvim result: res=%+v payload=%+v", res, openedPayload)
	}

	// Verify multi-candidate fallback when the primary socket fails and a secondary succeeds.
	secondSock := filepath.Join(t.TempDir(), "nvim.456.0")
	_ = os.WriteFile(secondSock, nil, 0o600)
	bothSrvs, _ := json.Marshal(map[string]state.NvimServerRecord{
		fakeSock:   {Server: fakeSock, Cwd: ws, PID: os.Getpid(), UpdatedAt: 200},
		secondSock: {Server: secondSock, Cwd: ws, PID: os.Getpid(), UpdatedAt: 100},
	})
	_ = os.WriteFile(filepath.Join(stateDir, "nvim-servers.json"), bothSrvs, 0o600)
	svc.probeNvimFn = func(_ context.Context, srv, cwd string) (*nvimSnapshotPayload, error) {
		if srv == fakeSock {
			return nil, errors.New("stale socket")
		}
		return &nvimSnapshotPayload{Server: srv, Cwd: cwd, File: "fallback.lua", Line: 7}, nil
	}
	svc.openNvimFn = func(_ context.Context, srv string, _ nvimOpenPayload) error {
		if srv == fakeSock {
			return errors.New("stale socket")
		}
		return nil
	}
	wcFallback, err := svc.GetWorkspaceContext(context.Background(), &sidekickv1.GetWorkspaceContextRequest{Cwd: ws})
	if err != nil {
		t.Fatal(err)
	}
	if !wcFallback.NvimConnected || wcFallback.NvimServer != secondSock || wcFallback.NvimFile != "fallback.lua" {
		t.Fatalf("expected fallback to %s, got %+v", secondSock, wcFallback)
	}
	resFallback, err := svc.OpenInNvim(context.Background(), "phone-1", &sidekickv1.OpenInNvimRequest{
		Tool: "codex",
		Cwd:  ws,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !resFallback.Opened || resFallback.NvimServer != secondSock {
		t.Fatalf("expected OpenInNvim fallback to %s, got %+v", secondSock, resFallback)
	}

	// Verify active_writer transient lock triggers backoff retry and succeeds once released.
	attempts := 0
	svc.openNvimFn = func(_ context.Context, srv string, _ nvimOpenPayload) error {
		if srv != fakeSock {
			return errors.New("unexpected secondary")
		}
		attempts++
		if attempts < 2 {
			return errors.New("active_writer: lock still releasing")
		}
		return nil
	}
	resRetry, err := svc.OpenInNvim(context.Background(), "phone-1", &sidekickv1.OpenInNvimRequest{
		Tool:           "codex",
		Cwd:            ws,
		ConversationId: "thr-retry",
	})
	if err != nil {
		t.Fatal(err)
	}
	if !resRetry.Opened || attempts != 2 || resRetry.NvimServer != fakeSock {
		t.Fatalf("expected active_writer retry to succeed on attempt 2, got res=%+v attempts=%d", resRetry, attempts)
	}
}
