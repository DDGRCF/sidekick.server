package config

import (
	"os"
	"path/filepath"
	"testing"
)

func TestLoadBridgeAndValidate(t *testing.T) {
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	sub := filepath.Join(ws, "proj")
	outside := filepath.Join(tmp, "outside")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	escapeLink := filepath.Join(ws, "escape")
	if err := os.Symlink(outside, escapeLink); err != nil {
		t.Fatal(err)
	}

	cfgPath := filepath.Join(tmp, "config.toml")
	tomlData := "relay_url = \"wss://relay.example.com\"\nworkspaces = [\"" + ws + "\"]\ntools = [\"codex\", \"pi\"]\n"
	if err := os.WriteFile(cfgPath, []byte(tomlData), 0o600); err != nil {
		t.Fatal(err)
	}

	cfg, err := LoadBridge(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.RelayURL != "wss://relay.example.com" {
		t.Fatalf("unexpected relay_url: %q", cfg.RelayURL)
	}
	if cfg.ScreenIdleMs != DefaultScreenIdleMs || cfg.MuxDumpLines != DefaultMuxDumpLines {
		t.Fatalf("unexpected defaults: %+v", cfg)
	}
	if !cfg.ValidateTool("codex") || cfg.ValidateTool("bash") {
		t.Fatalf("unexpected tool validation")
	}
	if got, err := cfg.ValidateWorkspace(sub); err != nil || got != sub {
		t.Fatalf("ValidateWorkspace(sub) = (%q, %v)", got, err)
	}
	if _, err := cfg.ValidateWorkspace(outside); err == nil {
		t.Fatal("expected error for outside directory")
	}
	if _, err := cfg.ValidateWorkspace(escapeLink); err == nil {
		t.Fatal("expected error for symlink escaping workspace")
	}
}

func TestLoadRelayEnvOverrides(t *testing.T) {
	tmp := t.TempDir()
	cfgPath := filepath.Join(tmp, "relay.toml")
	if err := os.WriteFile(cfgPath, []byte("listen = \"127.0.0.1:9090\"\ngh_allowed_logins = [\"alice\"]\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("RELAY_GH_CLIENT_ID", "cid")
	t.Setenv("RELAY_GH_CLIENT_SECRET", "csec")
	t.Setenv("RELAY_DB_PATH", "/data/relay.db")
	t.Setenv("RELAY_JWT_KEY_PATH", "/data/jwt.pem")

	cfg, err := LoadRelay(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Listen != "127.0.0.1:9090" || cfg.GHClientID != "cid" || cfg.GHClientSecret != "csec" ||
		cfg.DBPath != "/data/relay.db" || cfg.JWTKeyPath != "/data/jwt.pem" {
		t.Fatalf("unexpected relay config: %+v", cfg)
	}
}

func TestSaveBridgeWorkspacesPreservesFields(t *testing.T) {
	tmp := t.TempDir()
	ws1 := filepath.Join(tmp, "ws1")
	ws2 := filepath.Join(tmp, "ws2")
	cfgPath := filepath.Join(tmp, "nested", "config.toml")
	if err := os.MkdirAll(filepath.Dir(cfgPath), 0o700); err != nil {
		t.Fatal(err)
	}
	initial := `relay_url = "wss://relay.example.com"
workspaces = ["` + ws1 + `"]
tools = ["codex", "claude"]
log_level = "debug"

[tool_runtime_modes]
codex = "rpc"
`
	if err := os.WriteFile(cfgPath, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}

	if err := SaveBridgeWorkspaces(cfgPath, []string{ws1, ws2, ws1}); err != nil {
		t.Fatal(err)
	}

	cfg, err := LoadBridge(cfgPath)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.RelayURL != "wss://relay.example.com" || cfg.LogLevel != "debug" {
		t.Fatalf("lost existing fields: %+v", cfg)
	}
	if len(cfg.Tools) != 2 || cfg.ToolRuntimeModes["codex"] != "rpc" {
		t.Fatalf("lost tools or runtime modes: %+v", cfg)
	}
	if len(cfg.Workspaces) != 2 || cfg.Workspaces[0] != ws1 || cfg.Workspaces[1] != ws2 {
		t.Fatalf("unexpected saved workspaces: %v", cfg.Workspaces)
	}
	if err := SaveBridgeWorkspaces("", []string{ws1}); err == nil {
		t.Fatal("expected error for empty config path")
	}
}
