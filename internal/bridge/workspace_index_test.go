package bridge

import (
	"context"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

func TestCoreBuiltinCommandsContainCompactForAllListedAgents(t *testing.T) {
	agents := []string{"claude", "codex", "pi", "omp", "devin", "antigravity", "agy", "grok", ""}
	for _, agent := range agents {
		cmds := CoreBuiltinCommands(agent)
		if len(cmds) == 0 || len(cmds) > 8 {
			t.Fatalf("agent %q core commands count = %d, want 1..8 (lean)", agent, len(cmds))
		}
		hasCompact := slices.ContainsFunc(cmds, func(c *sidekickv1.SlashCommand) bool {
			return c.Name == "compact" && c.Source == sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_BUILTIN
		})
		if !hasCompact {
			t.Fatalf("agent %q missing /compact in CoreBuiltinCommands", agent)
		}
	}
}

func TestDiscoverCommandsScansSkillsSymlinksAndCustomPrompts(t *testing.T) {
	home := t.TempDir()
	ws := t.TempDir()

	// Project command with nested namespace directory.
	projCmd := filepath.Join(ws, ".claude", "commands", "frontend", "audit.md")
	if err := os.MkdirAll(filepath.Dir(projCmd), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(projCmd, []byte("---\ndescription: Audit mobile screens\n---\n# Body"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Symlinked user skill matching ~/.claude/skills/<name>/SKILL.md.
	realSkill := filepath.Join(home, ".agents", "skills", "unslop")
	if err := os.MkdirAll(realSkill, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(realSkill, "SKILL.md"), []byte("---\nname: unslop\ndescription: Polish UI\n---\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	claudeSkills := filepath.Join(home, ".claude", "skills")
	if err := os.MkdirAll(claudeSkills, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(realSkill, filepath.Join(claudeSkills, "unslop")); err != nil {
		t.Fatal(err)
	}

	cmds := DiscoverCommands(home, "claude", ws)
	byName := make(map[string]*sidekickv1.SlashCommand, len(cmds))
	for _, c := range cmds {
		byName[c.Name] = c
	}
	if c, ok := byName["compact"]; !ok || c.Source != sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_BUILTIN {
		t.Fatalf("expected builtin compact, got %+v", c)
	}
	if c, ok := byName["frontend:audit"]; !ok || c.Description != "Audit mobile screens" {
		t.Fatalf("expected project command frontend:audit, got %+v", c)
	}
	if c, ok := byName["unslop"]; !ok || c.Source != sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_SKILL {
		t.Fatalf("expected symlinked skill unslop, got %+v", c)
	}
}

func TestServiceListFilesAllowlistAndRanking(t *testing.T) {
	ws := t.TempDir()
	outside := t.TempDir()
	for _, rel := range []string{"src/App.kt", "src/SessionScreen.kt", "README.md", "node_modules/ignored.js"} {
		p := filepath.Join(ws, rel)
		if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(p, []byte("ok"), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	svc, err := NewService(config.BridgeConfig{Workspaces: []string{ws}})
	if err != nil {
		t.Fatal(err)
	}

	// Reject outside workspace.
	if _, err := svc.ListFiles(context.Background(), "", outside, "", 20); err == nil {
		t.Fatal("expected forbidden error for outside workspace")
	}

	resp, err := svc.ListFiles(context.Background(), "", ws, "sess", 10)
	if err != nil {
		t.Fatal(err)
	}
	if len(resp.Files) != 1 || resp.Files[0].RelPath != "src/SessionScreen.kt" {
		t.Fatalf("unexpected filtered files: %+v", resp.Files)
	}

	allResp, err := svc.ListFiles(context.Background(), "", ws, "", 20)
	if err != nil {
		t.Fatal(err)
	}
	for _, f := range allResp.Files {
		if f.RelPath == "node_modules/ignored.js" {
			t.Fatalf("node_modules should be excluded, got %+v", allResp.Files)
		}
	}
}

func TestRemoteHandlerListFilesAndCommandsFrames(t *testing.T) {
	ws := t.TempDir()
	if err := os.WriteFile(filepath.Join(ws, "main.go"), []byte("package main"), 0o644); err != nil {
		t.Fatal(err)
	}
	svc, err := NewService(config.BridgeConfig{Workspaces: []string{ws}})
	if err != nil {
		t.Fatal(err)
	}
	// Replies are produced asynchronously by the dispatcher and unkeyed frames
	// may complete in any order, so match them by reply_to.
	sent := make(chan *sidekickv1.Frame, 4)
	rh := NewRemoteHandler(svc, "test-bridge", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		sent <- f
		return nil
	})
	rh.HandleFrame(context.Background(), "phone-1", &sidekickv1.Frame{
		Id: 1,
		Body: &sidekickv1.Frame_ListFiles{ListFiles: &sidekickv1.ListFilesRequest{
			Cwd:   ws,
			Query: "main",
		}},
	})
	rh.HandleFrame(context.Background(), "phone-1", &sidekickv1.Frame{
		Id: 2,
		Body: &sidekickv1.Frame_ListCommands{ListCommands: &sidekickv1.ListCommandsRequest{
			Tool: "codex",
			Cwd:  ws,
		}},
	})
	replies := make(map[uint64]*sidekickv1.Frame)
	timer := time.After(4 * time.Second)
	for len(replies) < 2 {
		select {
		case f := <-sent:
			replies[f.ReplyTo] = f
		case <-timer:
			t.Fatalf("timed out waiting for replies, got %d", len(replies))
		}
	}
	if files := replies[1].GetFiles(); files == nil || len(files.Files) != 1 || files.Files[0].RelPath != "main.go" {
		t.Fatalf("unexpected files frame: %+v", replies[1])
	}
	if cmds := replies[2].GetCommands(); cmds == nil || len(cmds.Commands) == 0 || cmds.Commands[0].Name != "compact" {
		t.Fatalf("expected /compact first for codex commands frame, got %+v", replies[2])
	}
}

func TestRPCCommandsOnlyIncludeSupportedActions(t *testing.T) {
	for _, tool := range []string{"pi", "omp", "claude", "codex", "opencode", "grok", "antigravity", "devin"} {
		cmds := rpcCommands("", tool, "", []*sidekickv1.SlashCommand{{Name: "review", Description: "agent review"}})
		byName := map[string]*sidekickv1.SlashCommand{}
		for _, c := range cmds {
			if byName[c.Name] != nil {
				t.Fatal("duplicate", c.Name)
			}
			byName[c.Name] = c
		}
		for _, name := range []string{"compact", "model", "btw", "context", "quota", "diff"} {
			if byName[name] == nil {
				t.Fatal(tool, name)
			}
		}
		if byName["clear"] != nil || byName["tree"] != nil || byName["review"].GetDescription() != "agent review" {
			t.Fatal(tool, cmds)
		}
	}
}
