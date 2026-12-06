package runtime

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/pelletier/go-toml/v2"
)

// ParseRuntimeMode normalizes config or CLI mode strings into proto RuntimeMode values.
func ParseRuntimeMode(raw string) (sidekickv1.RuntimeMode, bool) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "approval-required", "approval_required", "default", "untrusted", "on-failure", "plan":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED, true
	case "auto-accept-edits", "auto_accept_edits", "acceptedits":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS, true
	case "auto", "on-request":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO, true
	case "full-access", "full_access", "never", "bypasspermissions", "dontask":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS, true
	default:
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
}

func resolveLocalDefaultRuntimeMode(
	tool, cwd, defaultOverride string,
	toolOverrides map[string]string,
	homeDir string,
) sidekickv1.RuntimeMode {
	canonical := CanonicalTool(tool)
	for k, v := range toolOverrides {
		if CanonicalTool(k) == canonical {
			if mode, ok := ParseRuntimeMode(v); ok {
				return mode
			}
		}
	}
	if mode, ok := ParseRuntimeMode(defaultOverride); ok {
		return mode
	}
	home := strings.TrimSpace(homeDir)
	if home == "" {
		home, _ = os.UserHomeDir()
	}

	switch canonical {
	case "pi":
		if mode, ok := readJSONModeField(
			filepath.Join(home, ".pi", "agent", "settings.json"),
			"runtimeMode", "permissionMode",
		); ok {
			return mode
		}
		// Local interactive `pi` executes tools without confirmation prompts by default.
		return sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS
	case "omp":
		if mode, ok := readJSONModeField(
			filepath.Join(home, ".omp", "agent", "settings.json"),
			"runtimeMode", "permissionMode",
		); ok {
			return mode
		}
		// Local interactive `omp` executes tools without confirmation prompts by default.
		return sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS
	case "grok":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	case "codex":
		if mode, ok := readCodexConfigMode(filepath.Join(home, ".codex", "config.toml")); ok {
			return mode
		}
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	case "claude":
		paths := make([]string, 0, 4)
		if strings.TrimSpace(cwd) != "" {
			paths = append(paths,
				filepath.Join(cwd, ".claude", "settings.local.json"),
				filepath.Join(cwd, ".claude", "settings.json"),
			)
		}
		if home != "" {
			paths = append(paths,
				filepath.Join(home, ".claude", "settings.local.json"),
				filepath.Join(home, ".claude", "settings.json"),
			)
		}
		for _, p := range paths {
			if mode, ok := readClaudeSettingsMode(p); ok {
				return mode
			}
		}
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	case "antigravity":
		if mode, ok := readJSONModeField(
			filepath.Join(home, ".gemini", "antigravity-cli", "settings.json"),
			"permissionMode", "approvalMode",
		); ok {
			return mode
		}
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	case "devin":
		if mode, ok := readJSONModeField(
			filepath.Join(home, ".config", "devin", "settings.json"),
			"permissionMode", "approvalMode",
		); ok {
			return mode
		}
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	default:
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	}
}

func readJSONModeField(path string, keys ...string) (sidekickv1.RuntimeMode, bool) {
	if strings.TrimSpace(path) == "" {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	var obj map[string]any
	if json.Unmarshal(raw, &obj) != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	for _, k := range keys {
		if val, ok := obj[k].(string); ok {
			if mode, ok := ParseRuntimeMode(val); ok {
				return mode, true
			}
		}
	}
	return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
}

func readCodexConfigMode(path string) (sidekickv1.RuntimeMode, bool) {
	if strings.TrimSpace(path) == "" {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	var cfg struct {
		ApprovalPolicy string `toml:"approval_policy"`
	}
	if toml.Unmarshal(raw, &cfg) != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	return ParseRuntimeMode(cfg.ApprovalPolicy)
}

func readClaudeSettingsMode(path string) (sidekickv1.RuntimeMode, bool) {
	if strings.TrimSpace(path) == "" {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	var doc struct {
		Permissions struct {
			DefaultMode string `json:"defaultMode"`
		} `json:"permissions"`
	}
	if json.Unmarshal(raw, &doc) != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	return ParseRuntimeMode(doc.Permissions.DefaultMode)
}
