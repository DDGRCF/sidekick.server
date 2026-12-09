// Package config loads TOML configuration and enforces workspace/tool allowlists
// for sidekick-bridge and sidekick-relay.
package config

import (
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/pelletier/go-toml/v2"
)

// Default bridge configuration limits and intervals.
const (
	DefaultScreenIdleMs  = 120
	DefaultMuxDumpLines  = 2000
	DefaultMaxInputBytes = 65536
)

// BridgeConfig configures the local sidekick-bridge daemon.
type BridgeConfig struct {
	RelayURL           string            `toml:"relay_url"`
	Workspaces         []string          `toml:"workspaces"`
	Tools              []string          `toml:"tools"`
	StateDir           string            `toml:"state_dir"`
	AuditLog           string            `toml:"audit_log"`
	NvimRepo           string            `toml:"nvim_repo"`
	TmuxSocket         string            `toml:"tmux_socket"`
	ScreenIdleMs       int               `toml:"screen_idle_ms"`
	MuxDumpLines       int               `toml:"mux_dump_lines"`
	MaxInputBytes      int               `toml:"max_input_bytes"`
	LogLevel           string            `toml:"log_level"`
	LogFormat          string            `toml:"log_format"`
	DefaultRuntimeMode string            `toml:"default_runtime_mode"`
	ToolRuntimeModes   map[string]string `toml:"tool_runtime_modes"`
	// DefaultThinkingLevel overrides the thinking effort a new native session starts with.
	// Empty means "read the agent's own config" (see runtime.resolveLocalDefaultThinkingLevel).
	DefaultThinkingLevel string            `toml:"default_thinking_level"`
	ToolThinkingLevels   map[string]string `toml:"tool_thinking_levels"`
}

// RelayConfig configures the public sidekick-relay server.
type RelayConfig struct {
	Listen          string   `toml:"listen"`
	PublicURL       string   `toml:"public_url"`
	GHClientID      string   `toml:"gh_client_id"`
	GHClientSecret  string   `toml:"gh_client_secret"`
	GHAllowedLogins []string `toml:"gh_allowed_logins"`
	AdminLogins     []string `toml:"admin_logins"`
	RequireTOTP     bool     `toml:"require_totp"`
	AccessTTL       string   `toml:"access_ttl"`
	RefreshTTL      string   `toml:"refresh_ttl"`
	DBPath          string   `toml:"db_path"`
	JWTKeyPath      string   `toml:"jwt_key_path"`

	// DevLogin enables a password-less local admin session for development.
	// It is only honoured for loopback clients; see auth.Server.handleDevLogin.
	DevLogin bool `toml:"dev_login"`

	LogLevel  string `toml:"log_level"`
	LogFormat string `toml:"log_format"`
}

// DefaultBridgeConfig returns sensible defaults for sidekick-bridge.
func DefaultBridgeConfig() BridgeConfig {
	return BridgeConfig{
		Tools:         []string{"codex", "claude", "pi", "omp", "devin", "antigravity", "grok", "opencode"},
		AuditLog:      "~/.local/state/sidekick-bridge/audit.jsonl",
		ScreenIdleMs:  DefaultScreenIdleMs,
		MuxDumpLines:  DefaultMuxDumpLines,
		MaxInputBytes: DefaultMaxInputBytes,
		LogLevel:      "info",
		LogFormat:     "text",
	}
}

// DefaultBridgeConfigPath returns ~/.config/sidekick-bridge/config.toml.
func DefaultBridgeConfigPath() (string, error) {
	base, err := os.UserConfigDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(base, "sidekick-bridge", "config.toml"), nil
}

// DefaultBridgeDataDir returns ~/.local/share/sidekick-bridge.
func DefaultBridgeDataDir() (string, error) {
	if xdg := os.Getenv("XDG_DATA_HOME"); xdg != "" {
		return filepath.Join(xdg, "sidekick-bridge"), nil
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".local", "share", "sidekick-bridge"), nil
}

// DefaultBridgeConfigDir returns ~/.config/sidekick-bridge.
func DefaultBridgeConfigDir() (string, error) {
	if xdg := os.Getenv("XDG_CONFIG_HOME"); xdg != "" {
		return filepath.Join(xdg, "sidekick-bridge"), nil
	}
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".config", "sidekick-bridge"), nil
}

// DefaultBridgeSocketPath returns $XDG_RUNTIME_DIR/sidekick-bridge.sock or a per-UID fallback.
func DefaultBridgeSocketPath() string {
	if dir := os.Getenv("XDG_RUNTIME_DIR"); dir != "" {
		return filepath.Join(dir, "sidekick-bridge.sock")
	}
	return filepath.Join(os.TempDir(), fmt.Sprintf("sidekick-bridge-%d.sock", os.Getuid()))
}

// LoadBridge loads BridgeConfig from path; if path does not exist, defaults are returned.
func LoadBridge(path string) (BridgeConfig, error) {
	cfg := DefaultBridgeConfig()
	if path != "" {
		expanded, err := ExpandHome(path)
		if err != nil {
			return cfg, err
		}
		data, err := os.ReadFile(expanded)
		if err != nil {
			if !errors.Is(err, os.ErrNotExist) {
				return cfg, err
			}
		} else if err := toml.Unmarshal(data, &cfg); err != nil {
			return cfg, fmt.Errorf("parse bridge config: %w", err)
		}
	}
	if cfg.ScreenIdleMs <= 0 {
		cfg.ScreenIdleMs = DefaultScreenIdleMs
	}
	if cfg.MuxDumpLines <= 0 {
		cfg.MuxDumpLines = DefaultMuxDumpLines
	}
	if cfg.MaxInputBytes <= 0 {
		cfg.MaxInputBytes = DefaultMaxInputBytes
	}
	for i, ws := range cfg.Workspaces {
		exp, err := ExpandHome(ws)
		if err != nil {
			return cfg, err
		}
		cfg.Workspaces[i] = exp
	}
	if cfg.StateDir != "" {
		exp, err := ExpandHome(cfg.StateDir)
		if err != nil {
			return cfg, err
		}
		cfg.StateDir = exp
	}
	if cfg.AuditLog != "" {
		exp, err := ExpandHome(cfg.AuditLog)
		if err != nil {
			return cfg, err
		}
		cfg.AuditLog = exp
	}
	if cfg.NvimRepo != "" {
		exp, err := ExpandHome(cfg.NvimRepo)
		if err != nil {
			return cfg, err
		}
		cfg.NvimRepo = exp
	}
	return cfg, nil
}

// SaveBridgeWorkspaces atomically updates the workspaces array in the bridge
// config TOML file at path while preserving all other fields.
func SaveBridgeWorkspaces(path string, workspaces []string) error {
	if strings.TrimSpace(path) == "" {
		return errors.New("empty config path")
	}
	expanded, err := ExpandHome(path)
	if err != nil {
		return err
	}

	cleaned := make([]string, 0, len(workspaces))
	seen := make(map[string]struct{}, len(workspaces))
	for _, ws := range workspaces {
		trimmed := strings.TrimSpace(ws)
		if trimmed == "" {
			continue
		}
		expWs, err := ExpandHome(trimmed)
		if err != nil {
			return err
		}
		expWs = filepath.Clean(expWs)
		if _, ok := seen[expWs]; ok {
			continue
		}
		seen[expWs] = struct{}{}
		cleaned = append(cleaned, expWs)
	}

	doc := make(map[string]any)
	data, err := os.ReadFile(expanded)
	if err != nil {
		if !errors.Is(err, os.ErrNotExist) {
			return fmt.Errorf("read bridge config: %w", err)
		}
	} else if len(strings.TrimSpace(string(data))) > 0 {
		if err := toml.Unmarshal(data, &doc); err != nil {
			return fmt.Errorf("parse bridge config: %w", err)
		}
	}
	doc["workspaces"] = cleaned

	encoded, err := toml.Marshal(doc)
	if err != nil {
		return fmt.Errorf("encode bridge config: %w", err)
	}

	dir := filepath.Dir(expanded)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create config dir: %w", err)
	}
	tmp, err := os.CreateTemp(dir, ".config-*.tmp")
	if err != nil {
		return fmt.Errorf("create temp config: %w", err)
	}
	tmpPath := tmp.Name()
	cleanupTmp := true
	defer func() {
		if cleanupTmp {
			_ = os.Remove(tmpPath)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("chmod temp config: %w", err)
	}
	if _, err := tmp.Write(encoded); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("write temp config: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return fmt.Errorf("sync temp config: %w", err)
	}
	if err := tmp.Close(); err != nil {
		return fmt.Errorf("close temp config: %w", err)
	}
	if err := os.Rename(tmpPath, expanded); err != nil {
		return fmt.Errorf("replace bridge config: %w", err)
	}
	cleanupTmp = false
	return nil
}

// ValidateTool returns true if tool is present in the allowlist.
func (c BridgeConfig) ValidateTool(tool string) bool {
	return tool != "" && slices.Contains(c.Tools, tool)
}

// ValidateWorkspace resolves symlinks on cwd and checks that it falls inside
// at least one allowlisted workspace directory.
func (c BridgeConfig) ValidateWorkspace(cwd string) (string, error) {
	if cwd == "" {
		return "", errors.New("empty cwd")
	}
	if len(c.Workspaces) == 0 {
		return "", errors.New("no workspaces configured")
	}
	expanded, err := ExpandHome(cwd)
	if err != nil {
		return "", err
	}
	resolvedCwd, err := filepath.EvalSymlinks(expanded)
	if err != nil {
		return "", fmt.Errorf("resolve cwd: %w", err)
	}
	info, err := os.Stat(resolvedCwd)
	if err != nil || !info.IsDir() {
		return "", errors.New("cwd is not an existing directory")
	}
	for _, ws := range c.Workspaces {
		wsResolved, err := filepath.EvalSymlinks(ws)
		if err != nil {
			continue
		}
		rel, err := filepath.Rel(wsResolved, resolvedCwd)
		if err != nil {
			continue
		}
		if rel == "." || (!strings.HasPrefix(rel, ".."+string(filepath.Separator)) && rel != "..") {
			return resolvedCwd, nil
		}
	}
	return "", fmt.Errorf("cwd %q is outside configured workspaces", cwd)
}

// DefaultRelayConfig returns defaults for sidekick-relay.
func DefaultRelayConfig() RelayConfig {
	return RelayConfig{
		Listen:      "0.0.0.0:8080",
		PublicURL:   "http://localhost:8080",
		RequireTOTP: true,
		AccessTTL:   "15m",
		RefreshTTL:  "720h",
		DBPath:      "relay.db",
		JWTKeyPath:  "jwt-ed25519.pem",
		LogLevel:    "info",
		LogFormat:   "text",
	}
}

// LoadRelay loads RelayConfig from path (optional if missing) and applies RELAY_* env overrides.
func LoadRelay(path string) (RelayConfig, error) {
	cfg := DefaultRelayConfig()
	if path != "" {
		data, err := os.ReadFile(path)
		if err != nil {
			if !errors.Is(err, os.ErrNotExist) {
				return cfg, err
			}
		} else if err := toml.Unmarshal(data, &cfg); err != nil {
			return cfg, fmt.Errorf("parse relay config: %w", err)
		}
	}
	if v := os.Getenv("RELAY_GH_CLIENT_ID"); v != "" {
		cfg.GHClientID = v
	}
	if v := os.Getenv("RELAY_GH_CLIENT_SECRET"); v != "" {
		cfg.GHClientSecret = v
	}
	if v := os.Getenv("RELAY_JWT_KEY_PATH"); v != "" {
		cfg.JWTKeyPath = v
	}
	if v := os.Getenv("RELAY_DB_PATH"); v != "" {
		cfg.DBPath = v
	}
	if v := os.Getenv("RELAY_REQUIRE_TOTP"); v != "" {
		cfg.RequireTOTP = v == "1" || strings.EqualFold(v, "true")
	}
	if v := os.Getenv("RELAY_DEV_LOGIN"); v != "" {
		cfg.DevLogin = v == "1" || strings.EqualFold(v, "true")
	}
	if v := os.Getenv("RELAY_LOG_LEVEL"); v != "" {
		cfg.LogLevel = v
	}
	if v := os.Getenv("RELAY_LOG_FORMAT"); v != "" {
		cfg.LogFormat = v
	}
	return cfg, nil
}

// AccessDuration parses AccessTTL (defaults to 15m).
func (c RelayConfig) AccessDuration() (time.Duration, error) {
	if c.AccessTTL == "" {
		return 15 * time.Minute, nil
	}
	return time.ParseDuration(c.AccessTTL)
}

// RefreshDuration parses RefreshTTL (defaults to 720h).
func (c RelayConfig) RefreshDuration() (time.Duration, error) {
	if c.RefreshTTL == "" {
		return 720 * time.Hour, nil
	}
	return time.ParseDuration(c.RefreshTTL)
}

// ExpandHome expands a leading "~" or "~/" using os.UserHomeDir.
func ExpandHome(p string) (string, error) {
	if p == "~" || strings.HasPrefix(p, "~/") {
		home, err := os.UserHomeDir()
		if err != nil {
			return "", err
		}
		return filepath.Join(home, p[1:]), nil
	}
	return p, nil
}
