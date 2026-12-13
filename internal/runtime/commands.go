package runtime

import (
	"context"
	"encoding/json"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type commandSpec struct {
	Name         string `json:"name"`
	Description  string `json:"description"`
	ArgumentHint string `json:"argumentHint"`
	Input        *struct {
		Hint string `json:"hint"`
	} `json:"input"`
}

// Agent announcements replace the previous catalog, including when it becomes empty.
func (s *sessionBase) replaceCommands(specs []commandSpec) {
	commands := make([]*sidekickv1.SlashCommand, 0, len(specs))
	for _, spec := range specs {
		name := strings.TrimPrefix(strings.TrimSpace(spec.Name), "/")
		if name == "" || strings.ContainsAny(name, " \t\r\n") {
			continue
		}
		hint := spec.ArgumentHint
		if spec.Input != nil {
			hint = spec.Input.Hint
		}
		commands = append(commands, &sidekickv1.SlashCommand{Name: name, Description: spec.Description, ArgsHint: hint, Source: sidekickv1.SlashCommandSource_SLASH_COMMAND_SOURCE_PLUGIN})
	}
	s.mu.Lock()
	s.commands = commands
	s.mu.Unlock()
}

// Returned commands are immutable snapshots.
func (s *sessionBase) RuntimeCommands(context.Context) []*sidekickv1.SlashCommand {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.commands
}

func (s *piRPCSession) RuntimeCommands(ctx context.Context) []*sidekickv1.SlashCommand {
	// Command discovery must never hold up startup or compete with an active turn.
	s.mu.Lock()
	refresh := s.tool == "pi" && !s.inAgentTurn.Load() && time.Since(s.commandsChecked) > time.Minute
	if refresh {
		s.commandsChecked = time.Now()
	}
	s.mu.Unlock()
	if refresh {
		ctx, cancel := context.WithTimeout(ctx, 800*time.Millisecond)
		defer cancel()
		env, err := s.callRPC(ctx, map[string]any{"type": "get_commands"})
		var result struct {
			Commands []commandSpec `json:"commands"`
		}
		if err == nil && env.Success && json.Unmarshal(env.Data, &result) == nil && result.Commands != nil {
			s.replaceCommands(result.Commands)
		}
	}
	return s.sessionBase.RuntimeCommands(ctx)
}
