package state

import (
	"os"
	"path/filepath"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestReadNativeActivity(t *testing.T) {
	stateDir := t.TempDir()
	eventsDir := filepath.Join(stateDir, "events")
	if err := os.MkdirAll(eventsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	now := time.Date(2026, 12, 1, 15, 0, 0, 0, time.UTC)

	// Claude PreToolUse -> WORKING with tool name.
	claudeFile := filepath.Join(eventsDir, "claude-c1.jsonl")
	if err := os.WriteFile(claudeFile, []byte(
		`{"hookEventName":"SessionStart","timestamp":"2026-12-01T14:58:00Z"}`+"\n"+
			`{"hookEventName":"PreToolUse","toolName":"bash","timestamp":"2026-12-01T14:59:50Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok := ReadNativeActivity(stateDir, "claude", "c1", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || got.StatusText != "运行 bash" {
		t.Fatalf("claude PreToolUse = (%+v, %v)", got, ok)
	}

	// Pi PermissionRequest -> WAITING_APPROVAL, then Stop -> IDLE.
	piFile := filepath.Join(eventsDir, "pi-p1.events.jsonl")
	if err := os.WriteFile(piFile, []byte(
		`{"type":"ui_prompt_start","timestamp":"2026-12-01T14:59:40Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "pi", "p1", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT {
		t.Fatalf("pi ui_prompt_start = (%+v, %v)", got, ok)
	}

	// Antigravity shared agy-unknown.jsonl filters by conversationId.
	agyFile := filepath.Join(eventsDir, "agy-unknown.jsonl")
	if err := os.WriteFile(agyFile, []byte(
		`{"conversationId":"conv-a","hookEventName":"PreInvocation","timestamp":"2026-12-01T14:59:55Z"}`+"\n"+
			`{"conversationId":"conv-b","hookEventName":"PostInvocation","timestamp":"2026-12-01T14:59:58Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "antigravity", "conv-a", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("agy conv-a = (%+v, %v)", got, ok)
	}
	got, ok = ReadNativeActivity(stateDir, "antigravity", "conv-b", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("agy conv-b = (%+v, %v)", got, ok)
	}

	// Stale WORKING (>15m) downgrades to IDLE.
	staleFile := filepath.Join(eventsDir, "codex-old.jsonl")
	if err := os.WriteFile(staleFile, []byte(
		`{"hookEventName":"UserPromptSubmit","timestamp":"2026-12-01T14:00:00Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "codex", "old", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("stale working = (%+v, %v), want IDLE", got, ok)
	}
}
