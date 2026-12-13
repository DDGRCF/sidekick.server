package runtime

import (
	"context"
	"testing"
)

func TestCommandsFromAgentAnnouncements(t *testing.T) {
	for _, tool := range []string{"claude", "omp", "opencode", "grok", "antigravity", "devin"} {
		t.Run(tool, func(t *testing.T) {
			base := newSessionBase(StartSpec{Tool: tool, SID: "test"}, 0)
			switch tool {
			case "claude":
				s := &claudeRPCSession{sessionBase: base}
				s.applyInitializeResponse([]byte(`{"response":{"response":{"commands":[{"name":"review","argumentHint":"target"}]}}}`))
			case "omp":
				s := &piRPCSession{sessionBase: base}
				s.handleLine([]byte(`{"type":"available_commands_update","commands":[{"name":"review","input":{"hint":"target"}}]}`))
			default:
				s := &acpRPCSession{sessionBase: base}
				s.handleSessionUpdate([]byte(`{"update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"/review","input":{"hint":"target"}}]}}`))
			}
			got := base.RuntimeCommands(context.Background())
			if len(got) != 1 || got[0].Name != "review" || got[0].ArgsHint != "target" {
				t.Fatal(got)
			}
			base.replaceCommands(nil)
			if len(base.RuntimeCommands(context.Background())) != 0 {
				t.Fatal("stale catalog")
			}
		})
	}
}
