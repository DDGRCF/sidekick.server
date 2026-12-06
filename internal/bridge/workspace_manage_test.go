package bridge

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

func TestBrowseHostDirsHomeHiddenGitAndWorkspaceBadges(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	wsExisting := filepath.Join(home, "ExistingWs")
	gitProj := filepath.Join(home, "GitProj")
	hiddenDir := filepath.Join(home, ".hidden")
	plainFile := filepath.Join(home, "notes.txt")

	for _, dir := range []string{wsExisting, filepath.Join(gitProj, ".git"), hiddenDir} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(plainFile, []byte("hi"), 0o644); err != nil {
		t.Fatal(err)
	}

	svc, err := NewService(config.BridgeConfig{
		Workspaces: []string{wsExisting},
		Tools:      []string{"codex"},
	})
	if err != nil {
		t.Fatal(err)
	}
	svc.homeDirFn = func() (string, error) { return home, nil }

	resp, err := svc.BrowseHostDirs(context.Background(), "", false)
	if err != nil {
		t.Fatal(err)
	}
	if resp.GetCurrentPath() != home || resp.GetHomePath() != home || resp.GetParentPath() != "" {
		t.Fatalf("unexpected browse paths: current=%q home=%q parent=%q", resp.GetCurrentPath(), resp.GetHomePath(), resp.GetParentPath())
	}
	if len(resp.GetDirs()) != 2 {
		t.Fatalf("expected 2 visible dirs (no file, no hidden), got %+v", resp.GetDirs())
	}
	if resp.Dirs[0].GetName() != "ExistingWs" || !resp.Dirs[0].GetIsWorkspace() || resp.Dirs[0].GetIsGitRepo() {
		t.Fatalf("unexpected first dir entry: %+v", resp.Dirs[0])
	}
	if resp.Dirs[1].GetName() != "GitProj" || resp.Dirs[1].GetIsWorkspace() || !resp.Dirs[1].GetIsGitRepo() {
		t.Fatalf("unexpected second dir entry: %+v", resp.Dirs[1])
	}

	withHidden, err := svc.BrowseHostDirs(context.Background(), "~", true)
	if err != nil {
		t.Fatal(err)
	}
	if len(withHidden.GetDirs()) != 3 || withHidden.Dirs[0].GetName() != ".hidden" {
		t.Fatalf("expected .hidden when includeHidden=true, got %+v", withHidden.GetDirs())
	}

	childResp, err := svc.BrowseHostDirs(context.Background(), gitProj, false)
	if err != nil {
		t.Fatal(err)
	}
	if childResp.GetParentPath() != home {
		t.Fatalf("expected parent %q, got %q", home, childResp.GetParentPath())
	}
}

func TestBrowseHostDirsAllowsConfiguredWorkspaceAndBlocksEscapes(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	extWs := filepath.Join(tmp, "external-ws")
	extSub := filepath.Join(extWs, "sub")
	outside := filepath.Join(tmp, "outside")
	for _, dir := range []string{home, extSub, outside} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	escapeLink := filepath.Join(home, "escape-link")
	if err := os.Symlink(outside, escapeLink); err != nil {
		t.Fatal(err)
	}

	svc, err := NewService(config.BridgeConfig{
		Workspaces: []string{extWs},
		Tools:      []string{"codex"},
	})
	if err != nil {
		t.Fatal(err)
	}
	svc.homeDirFn = func() (string, error) { return home, nil }

	homeResp, err := svc.BrowseHostDirs(context.Background(), home, false)
	if err != nil {
		t.Fatal(err)
	}
	if len(homeResp.GetDirs()) != 0 {
		t.Fatalf("expected escape symlink to be excluded, got %+v", homeResp.GetDirs())
	}

	for _, forbidden := range []string{outside, escapeLink} {
		_, err := svc.BrowseHostDirs(context.Background(), forbidden, false)
		var berr *Error
		if !errors.As(err, &berr) || berr.Code != sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN {
			t.Fatalf("expected FORBIDDEN for %q, got %v", forbidden, err)
		}
	}

	extResp, err := svc.BrowseHostDirs(context.Background(), extWs, false)
	if err != nil {
		t.Fatal(err)
	}
	if extResp.GetParentPath() != "" || len(extResp.GetDirs()) != 1 || extResp.Dirs[0].GetName() != "sub" {
		t.Fatalf("unexpected external workspace browse response: %+v", extResp)
	}
}

func TestAddWorkspaceCreatesDirPersistsConfigAndUpdatesValidation(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	initialWs := filepath.Join(home, "initial")
	if err := os.MkdirAll(initialWs, 0o755); err != nil {
		t.Fatal(err)
	}
	cfgPath := filepath.Join(tmp, "config.toml")
	if err := os.WriteFile(cfgPath, []byte("relay_url = \"wss://relay.example.com\"\nworkspaces = [\""+initialWs+"\"]\ntools = [\"codex\"]\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := config.LoadBridge(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.ConfigPath = cfgPath
	svc.homeDirFn = func() (string, error) { return home, nil }

	notesResp, err := svc.AddWorkspace(context.Background(), "dev-1", &sidekickv1.AddWorkspaceRequest{
		ParentPath:        home,
		FolderName:        "scratch-notes",
		RegisterWorkspace: false,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !notesResp.GetCreatedDir() || notesResp.GetAdded() || len(notesResp.GetWorkspaces()) != 1 {
		t.Fatalf("expected folder-only creation without workspace registration, got %+v", notesResp)
	}

	newProjResp, err := svc.AddWorkspace(context.Background(), "dev-1", &sidekickv1.AddWorkspaceRequest{
		ParentPath:        home,
		FolderName:        "brand-new-app",
		RegisterWorkspace: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if !newProjResp.GetCreatedDir() || !newProjResp.GetAdded() || len(newProjResp.GetWorkspaces()) != 2 {
		t.Fatalf("expected dir created & workspace registered, got %+v", newProjResp)
	}
	newProjPath := filepath.Join(home, "brand-new-app")
	if newProjResp.GetPath() != newProjPath {
		t.Fatalf("unexpected path: %q", newProjResp.GetPath())
	}
	if _, err := svc.validateWorkspace(newProjPath); err != nil {
		t.Fatalf("validateWorkspace failed for newly registered workspace: %v", err)
	}
	if got := svc.Media.workspacesSnapshot(); len(got) != 2 || got[1] != newProjPath {
		t.Fatalf("MediaStore workspaces not synced: %v", got)
	}

	persisted, err := config.LoadBridge(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if persisted.RelayURL != "wss://relay.example.com" || len(persisted.Workspaces) != 2 || persisted.Workspaces[1] != newProjPath {
		t.Fatalf("config.toml not persisted cleanly: %+v", persisted)
	}

	dupResp, err := svc.AddWorkspace(context.Background(), "dev-1", &sidekickv1.AddWorkspaceRequest{
		Path:              newProjPath,
		RegisterWorkspace: true,
	})
	if err != nil {
		t.Fatal(err)
	}
	if dupResp.GetAdded() || dupResp.GetCreatedDir() || len(dupResp.GetWorkspaces()) != 2 {
		t.Fatalf("expected duplicate add to be idempotent, got %+v", dupResp)
	}

	hello := svc.HelloInfo("bridge", nil)
	hasCap := false
	for _, c := range hello.GetCapabilities() {
		if c == "workspace_manage" {
			hasCap = true
			break
		}
	}
	if !hasCap || len(hello.GetWorkspaces()) != 2 {
		t.Fatalf("HelloInfo missing capability or updated workspaces: caps=%v ws=%v", hello.GetCapabilities(), hello.GetWorkspaces())
	}
}

func TestAddWorkspaceValidationErrors(t *testing.T) {
	tmp := t.TempDir()
	home := filepath.Join(tmp, "home")
	outside := filepath.Join(tmp, "outside")
	existing := filepath.Join(home, "existing")
	for _, dir := range []string{existing, outside} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	svc, err := NewService(config.BridgeConfig{Tools: []string{"codex"}})
	if err != nil {
		t.Fatal(err)
	}
	svc.homeDirFn = func() (string, error) { return home, nil }

	invalidReqs := []*sidekickv1.AddWorkspaceRequest{
		{ParentPath: home, FolderName: "../escape", RegisterWorkspace: true},
		{ParentPath: home, FolderName: "nested/dir", RegisterWorkspace: true},
		{ParentPath: home, FolderName: "..", RegisterWorkspace: false},
		{ParentPath: home, FolderName: "existing", RegisterWorkspace: true},
		{RegisterWorkspace: true},
	}
	for i, req := range invalidReqs {
		_, err := svc.AddWorkspace(context.Background(), "dev-1", req)
		var berr *Error
		if !errors.As(err, &berr) || berr.Code != sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT {
			t.Fatalf("case %d: expected INVALID_ARGUMENT, got %v", i, err)
		}
	}

	for _, req := range []*sidekickv1.AddWorkspaceRequest{
		{Path: outside, RegisterWorkspace: true},
		{ParentPath: outside, FolderName: "newdir", RegisterWorkspace: false},
	} {
		_, err := svc.AddWorkspace(context.Background(), "dev-1", req)
		var berr *Error
		if !errors.As(err, &berr) || berr.Code != sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN {
			t.Fatalf("expected FORBIDDEN, got %v", err)
		}
	}
}
