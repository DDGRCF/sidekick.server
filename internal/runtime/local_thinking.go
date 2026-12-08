package runtime

import (
	"os"
	"path/filepath"
	"strings"

	"github.com/spf13/viper"
)

// Local agent defaults for model and thinking effort.
//
// Every agent already exposes the live value over its RPC (`get_state`, `thread/start`,
// `get_settings`, ACP `configOptions`), so this file is *not* the primary source. It exists for
// the two cases the RPC cannot cover:
//
//   - a brand-new session, where the bridge must decide the initial level before the agent has
//     replayed its transcript;
//   - an agent that returns an empty thought level over the wire (ACP implementations vary).
//
// Reading the agent's own config means the phone inherits whatever the user configured for the
// desktop CLI, with no second place to keep in sync.

// thinkingLevelKeys lists, per canonical tool, the config keys that carry the default effort.
// Keys are tried in order: the first that yields a known level wins.
var thinkingLevelKeys = map[string][]string{
	"pi":          {"defaultThinkingLevel", "thinkingLevel"},
	"omp":         {"defaultThinkingLevel", "thinkingLevel"},
	"codex":       {"model_reasoning_effort", "reasoning_effort"},
	"claude":      {"effortLevel", "modelSettings.effortLevel"},
	"antigravity": {"thoughtLevel", "thinkingLevel", "reasoningEffort"},
	"gemini":      {"thoughtLevel", "thinkingLevel", "reasoningEffort"},
	"devin":       {"thoughtLevel", "thinkingLevel", "reasoningEffort"},
	"grok":        {"thoughtLevel", "thinkingLevel", "reasoningEffort"},
}

// modelKeys lists the config keys that carry the default model for tools whose CLI reads one.
var modelKeys = map[string][]string{
	"pi":    {"defaultModel", "model"},
	"omp":   {"defaultModel", "model"},
	"codex": {"model"},
}

// localConfigPaths returns candidate config files for a tool, highest precedence first.
// A tool with no entries is simply not file-backed (its RPC is the only source).
func localConfigPaths(tool, cwd, home string) []string {
	paths := func(names ...string) []string { return names }

	switch tool {
	case "pi":
		return paths(
			filepath.Join(cwd, ".pi", "agent", "settings.json"),
			filepath.Join(home, ".pi", "agent", "settings.json"),
		)
	case "omp":
		return paths(
			filepath.Join(cwd, ".omp", "agent", "settings.json"),
			filepath.Join(home, ".omp", "agent", "settings.json"),
		)
	case "codex":
		return paths(
			filepath.Join(cwd, ".codex", "config.toml"),
			filepath.Join(home, ".codex", "config.toml"),
		)
	case "claude":
		return paths(
			filepath.Join(cwd, ".claude", "settings.local.json"),
			filepath.Join(cwd, ".claude", "settings.json"),
			filepath.Join(home, ".claude", "settings.local.json"),
			filepath.Join(home, ".claude", "settings.json"),
		)
	case "antigravity", "gemini":
		return paths(filepath.Join(home, ".gemini", "antigravity-cli", "settings.json"))
	case "devin":
		return paths(
			filepath.Join(cwd, ".devin", "settings.json"),
			filepath.Join(home, ".config", "devin", "settings.json"),
		)
	case "grok":
		return paths(filepath.Join(home, ".grok", "settings.json"))
	default:
		return nil
	}
}

// readLocalConfigFile loads a JSON or TOML config into viper. Format is inferred from the
// extension, so one code path covers every agent's file layout.
func readLocalConfigFile(path string) (*viper.Viper, bool) {
	if strings.TrimSpace(path) == "" {
		return nil, false
	}
	if st, err := os.Stat(path); err != nil || st.IsDir() {
		return nil, false
	}
	v := viper.New()
	v.SetConfigFile(path)
	if err := v.ReadInConfig(); err != nil {
		return nil, false
	}
	return v, true
}

// lookupThinkingLevel walks the candidate keys of the first readable config file and returns the
// first value that names a real level. A nested key (Claude's `modelSettings.<model>.effortLevel`)
// needs the model id, so callers may pass it as an extra suffix.
func lookupThinkingLevel(tool, cwd, home, model string) string {
	keys := thinkingLevelKeys[tool]
	if len(keys) == 0 {
		return ""
	}
	home = strings.TrimSpace(home)
	if home == "" {
		home, _ = os.UserHomeDir()
	}
	for _, path := range localConfigPaths(tool, cwd, home) {
		v, ok := readLocalConfigFile(path)
		if !ok {
			continue
		}
		if lvl := firstKnownLevel(v, keys, tool, model); lvl != "" {
			return lvl
		}
	}
	return ""
}

func firstKnownLevel(v *viper.Viper, keys []string, tool, model string) string {
	for _, k := range keys {
		// Claude keeps one effort per model and falls back to a flat key.
		if model != "" {
			if lvl := normalizeLevel(v.GetString("modelSettings." + model + "." + k)); lvl != "" {
				return lvl
			}
		}
		if lvl := normalizeLevel(v.GetString(k)); lvl != "" {
			return lvl
		}
	}
	_ = tool
	return ""
}

// normalizeLevel accepts only levels the runtime understands; anything else is treated as absent
// so a typo in an agent config cannot leak into the UI as a bogus slider position.
func normalizeLevel(raw string) string {
	trimmed := strings.ToLower(strings.TrimSpace(raw))
	if thinkingLevelRank(trimmed) < 0 {
		return ""
	}
	return trimmed
}

// lookupLocalModel returns the tool's configured default model, or "" when it has none.
func lookupLocalModel(tool, cwd, home string) string {
	keys := modelKeys[tool]
	if len(keys) == 0 {
		return ""
	}
	home = strings.TrimSpace(home)
	if home == "" {
		home, _ = os.UserHomeDir()
	}
	for _, path := range localConfigPaths(tool, cwd, home) {
		v, ok := readLocalConfigFile(path)
		if !ok {
			continue
		}
		for _, k := range keys {
			if m := strings.TrimSpace(v.GetString(k)); m != "" {
				return m
			}
		}
	}
	return ""
}

// resolveLocalDefaultThinkingLevel picks the default effort for a new session.
// Precedence: explicit bridge override > agent's own config > whatever the RPC reported.
func resolveLocalDefaultThinkingLevel(
	tool, cwd, model, override string,
	toolOverrides map[string]string,
	homeDir, rpcReported string,
) string {
	if lvl := resolveThinkingOverride(tool, override, toolOverrides); lvl != "" {
		return lvl
	}
	home := strings.TrimSpace(homeDir)
	if home == "" {
		home, _ = os.UserHomeDir()
	}
	if lvl := lookupThinkingLevel(CanonicalTool(tool), cwd, home, model); lvl != "" {
		return lvl
	}
	return rpcReported
}

// resolveThinkingOverride returns the bridge-configured effort for a tool, if any.
// Per-tool entries outrank the global default; unknown level names are ignored so a typo in
// config.toml cannot blank out the session's effort.
func resolveThinkingOverride(tool, override string, toolOverrides map[string]string) string {
	canonical := CanonicalTool(tool)
	for k, v := range toolOverrides {
		if CanonicalTool(k) == canonical {
			if lvl := normalizeLevel(v); lvl != "" {
				return lvl
			}
		}
	}
	return normalizeLevel(override)
}
