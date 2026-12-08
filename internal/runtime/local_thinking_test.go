package runtime

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func writeConfig(t *testing.T, home, rel, body string) {
	t.Helper()
	path := filepath.Join(home, rel)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestLookupThinkingLevelFromAgentConfig(t *testing.T) {
	tests := []struct {
		name string
		tool string
		rel  string
		body string
		want string
	}{
		{
			name: "pi json",
			tool: "pi",
			rel:  ".pi/agent/settings.json",
			body: `{"defaultModel":"commandcode/deepseek","defaultThinkingLevel":"xhigh"}`,
			want: "xhigh",
		},
		{
			name: "codex toml",
			tool: "codex",
			rel:  ".codex/config.toml",
			body: "model = \"gpt-6.1\"\nmodel_reasoning_effort = \"low\"\n",
			want: "low",
		},
		{
			name: "claude per-model effort",
			tool: "claude",
			rel:  ".claude/settings.json",
			body: `{"model":"haiku","modelSettings":{"claude-opus-5-5":{"effortLevel":"high"}}}`,
			want: "high",
		},
		{
			name: "claude flat effort",
			tool: "claude",
			rel:  ".claude/settings.json",
			body: `{"effortLevel":"medium"}`,
			want: "medium",
		},
		{
			name: "unknown level is ignored",
			tool: "pi",
			rel:  ".pi/agent/settings.json",
			body: `{"defaultThinkingLevel":"turbo"}`,
			want: "",
		},
		{
			name: "missing file",
			tool: "pi",
			rel:  "",
			body: "",
			want: "",
		},
		{
			name: "malformed json is ignored",
			tool: "pi",
			rel:  ".pi/agent/settings.json",
			body: `{"defaultThinkingLevel":`,
			want: "",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			home := t.TempDir()
			cwd := filepath.Join(home, "repo")
			if err := os.MkdirAll(cwd, 0o755); err != nil {
				t.Fatal(err)
			}
			if tc.rel != "" {
				writeConfig(t, home, tc.rel, tc.body)
			}
			got := lookupThinkingLevel(tc.tool, cwd, home, "claude-opus-5-5")
			if got != tc.want {
				t.Fatalf("lookupThinkingLevel(%s) = %q, want %q", tc.tool, got, tc.want)
			}
		})
	}
}

func TestLookupThinkingLevelClaudePrefersRequestedModel(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	writeConfig(t, home, ".claude/settings.json", `{
		"modelSettings": {
			"claude-opus-5-5": {"effortLevel": "high"},
			"claude-sonnet-5-5": {"effortLevel": "low"}
		}
	}`)

	if got := lookupThinkingLevel("claude", cwd, home, "claude-sonnet-5-5"); got != "low" {
		t.Fatalf("sonnet effort = %q, want low", got)
	}
	if got := lookupThinkingLevel("claude", cwd, home, "claude-opus-5-5"); got != "high" {
		t.Fatalf("opus effort = %q, want high", got)
	}
	// An unknown model falls through to nothing rather than borrowing another model's effort.
	if got := lookupThinkingLevel("claude", cwd, home, "claude-unknown"); got != "" {
		t.Fatalf("unknown model effort = %q, want empty", got)
	}
}

func TestLookupThinkingLevelProjectOverridesHome(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	writeConfig(t, home, ".claude/settings.json", `{"effortLevel":"low"}`)
	writeConfig(t, home, ".claude/settings.local.json", `{"effortLevel":"max"}`)
	// Project-local settings outrank the home config, matching Claude's own precedence.
	writeConfig(t, home, filepath.Join("repo", ".claude", "settings.local.json"), `{"effortLevel":"medium"}`)

	if got := lookupThinkingLevel("claude", cwd, home, ""); got != "medium" {
		t.Fatalf("project local effort = %q, want medium", got)
	}
}

func TestResolveLocalDefaultThinkingLevelPrecedence(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	writeConfig(t, home, ".pi/agent/settings.json", `{"defaultThinkingLevel":"high"}`)

	tests := []struct {
		name     string
		override string
		toolOver map[string]string
		rpcLevel string
		want     string
	}{
		{name: "config file wins over rpc", want: "high", rpcLevel: "medium"},
		{name: "global override wins over file", override: "low", want: "low", rpcLevel: "medium"},
		{
			name:     "per-tool override wins over everything",
			override: "low",
			toolOver: map[string]string{"pi": "xhigh"},
			want:     "xhigh",
		},
		{name: "rpc reported used when file absent", want: "medium", rpcLevel: "medium"},
		{name: "unknown override is ignored", override: "turbo", want: "high", rpcLevel: "medium"},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			// The last case needs an empty home so the config file cannot win.
			effectiveHome := home
			if tc.name == "rpc reported used when file absent" {
				effectiveHome = t.TempDir()
			}
			got := resolveLocalDefaultThinkingLevel(
				"pi", cwd, "", tc.override, tc.toolOver, effectiveHome, tc.rpcLevel,
			)
			if got != tc.want {
				t.Fatalf("resolve = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestResolveThinkingOverrideIgnoresUnknownLevels(t *testing.T) {
	// A typo in config.toml must fall back to the agent's own value, never to "turbo".
	if got := resolveThinkingOverride("pi", "turbo", nil); got != "" {
		t.Fatalf("unknown global override = %q, want empty", got)
	}
	if got := resolveThinkingOverride("pi", "low", map[string]string{"pi": "nope"}); got != "low" {
		t.Fatalf("per-tool typo should fall back to global = %q, want low", got)
	}
	if got := resolveThinkingOverride("agy", "", map[string]string{"antigravity": "max"}); got != "max" {
		t.Fatalf("alias lookup = %q, want max", got)
	}
}

func TestResolveLocalDefaultThinkingLevelEmptyWhenNothingKnown(t *testing.T) {
	home := t.TempDir()
	if got := resolveLocalDefaultThinkingLevel("codex", home, "", "", nil, home, ""); got != "" {
		t.Fatalf("expected empty default, got %q", got)
	}
}

func TestLookupLocalModel(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	writeConfig(t, home, ".pi/agent/settings.json", `{"defaultModel":"commandcode/deepseek-v4"}`)
	writeConfig(t, home, ".codex/config.toml", "model = \"gpt-6.1-terra\"\n")

	if got := lookupLocalModel("pi", cwd, home); got != "commandcode/deepseek-v4" {
		t.Fatalf("pi model = %q", got)
	}
	if got := lookupLocalModel("codex", cwd, home); got != "gpt-6.1-terra" {
		t.Fatalf("codex model = %q", got)
	}
	// A tool with no model key configured reports nothing rather than inventing a default.
	if got := lookupLocalModel("claude", cwd, home); got != "" {
		t.Fatalf("claude model = %q, want empty", got)
	}
}

func TestLocalConfigPathsAreToolScoped(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	for _, tool := range []string{"pi", "omp", "codex", "claude", "antigravity", "devin", "grok"} {
		paths := localConfigPaths(tool, cwd, home)
		if len(paths) == 0 {
			t.Fatalf("%s has no config paths", tool)
		}
		for _, p := range paths {
			if !strings.HasPrefix(p, home) {
				t.Fatalf("%s path %q escapes home", tool, p)
			}
		}
	}
	if paths := localConfigPaths("shell", cwd, home); paths != nil {
		t.Fatalf("shell should not be file-backed, got %v", paths)
	}
}
