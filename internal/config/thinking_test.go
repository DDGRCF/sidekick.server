package config

import (
	"os"
	"path/filepath"
	"testing"
)

// The thinking fields are new surface area in config.toml; a typo in the struct tag would silently
// ignore them, so assert the file actually round-trips into the struct.
func TestLoadBridgeThinkingFields(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.toml")
	body := `workspaces = ["/tmp"]
tools = ["pi", "claude"]
default_thinking_level = "xhigh"
[tool_thinking_levels]
pi = "low"
claude = "max"
`
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}

	cfg, err := LoadBridge(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.DefaultThinkingLevel != "xhigh" {
		t.Fatalf("default_thinking_level = %q, want xhigh", cfg.DefaultThinkingLevel)
	}
	if cfg.ToolThinkingLevels["pi"] != "low" || cfg.ToolThinkingLevels["claude"] != "max" {
		t.Fatalf("tool_thinking_levels = %v", cfg.ToolThinkingLevels)
	}
}

// Saving workspaces rewrites the file; the thinking keys must survive that round-trip untouched.
func TestSaveBridgeWorkspacesPreservesThinkingFields(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.toml")
	body := `relay_url = "wss://relay.example.com"
workspaces = ["/tmp"]
default_thinking_level = "low"
[tool_thinking_levels]
codex = "high"
`
	if err := os.WriteFile(path, []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}

	if err := SaveBridgeWorkspaces(path, []string{"/tmp", "/var/tmp"}); err != nil {
		t.Fatal(err)
	}
	cfg, err := LoadBridge(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.DefaultThinkingLevel != "low" {
		t.Fatalf("default_thinking_level lost on save: %q", cfg.DefaultThinkingLevel)
	}
	if cfg.ToolThinkingLevels["codex"] != "high" {
		t.Fatalf("tool_thinking_levels lost on save: %v", cfg.ToolThinkingLevels)
	}
	if len(cfg.Workspaces) != 2 {
		t.Fatalf("workspaces = %v", cfg.Workspaces)
	}
}

// An unknown level name is not validated here on purpose: the runtime drops it later so the agent's
// own value survives. This test pins that the config layer stores it verbatim rather than erroring.
func TestLoadBridgeKeepsUnknownThinkingLevelForRuntimeToDrop(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.toml")
	if err := os.WriteFile(path, []byte("default_thinking_level = \"turbo\"\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := LoadBridge(path)
	if err != nil {
		t.Fatalf("unknown level must not fail config load: %v", err)
	}
	if cfg.DefaultThinkingLevel != "turbo" {
		t.Fatalf("stored %q", cfg.DefaultThinkingLevel)
	}
}
