package state

import (
	"os"
	"path/filepath"
	"strconv"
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
	// PostInvocation remains WORKING because tools may execute before Stop.
	agyFile := filepath.Join(eventsDir, "agy-unknown.jsonl")
	if err := os.WriteFile(agyFile, []byte(
		`{"conversationId":"conv-a","hookEventName":"PreInvocation","timestamp":"2026-12-01T14:59:55Z"}`+"\n"+
			`{"conversationId":"conv-b","hookEventName":"PostInvocation","timestamp":"2026-12-01T14:59:58Z"}`+"\n"+
			`{"conversationId":"conv-c","hookEventName":"PreInvocation","timestamp":"2026-12-01T14:59:50Z"}`+"\n"+
			`{"conversationId":"conv-c","hookEventName":"Stop","timestamp":"2026-12-01T14:59:59Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "antigravity", "conv-a", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("agy conv-a = (%+v, %v)", got, ok)
	}
	got, ok = ReadNativeActivity(stateDir, "antigravity", "conv-b", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("agy conv-b PostInvocation = (%+v, %v), want WORKING", got, ok)
	}
	got, ok = ReadNativeActivity(stateDir, "antigravity", "conv-c", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("agy conv-c Stop = (%+v, %v), want IDLE", got, ok)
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

	// Managed Pi .events.jsonl uses numeric `ts` ms and extraPaths / stateDir/pi/<id>.events.jsonl.
	piExtra := filepath.Join(t.TempDir(), "managed-pi.events.jsonl")
	recentMs := now.Add(-10 * time.Second).UnixMilli()
	staleMs := now.Add(-20 * time.Minute).UnixMilli()
	if err := os.WriteFile(piExtra, []byte(
		`{"ts":`+strconv.FormatInt(recentMs, 10)+`,"type":"tool_execution_start","toolName":"bash"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivityWithExtra(stateDir, "pi", "pi-managed", []string{piExtra}, now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || got.StatusText != "运行 bash" || got.UpdatedMs != recentMs {
		t.Fatalf("pi extra working = (%+v, %v), want WORKING/运行 bash", got, ok)
	}
	piDir := filepath.Join(stateDir, "pi")
	if err := os.MkdirAll(piDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(piDir, "pi-dir-conv.events.jsonl"), []byte(
		`{"ts":`+strconv.FormatInt(staleMs, 10)+`,"type":"tool_execution_start","toolName":"bash"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "pi", "pi-dir-conv", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("pi stale ts = (%+v, %v), want IDLE", got, ok)
	}
	if err := os.WriteFile(filepath.Join(piDir, "pi-end-conv.events.jsonl"), []byte(
		`{"ts":`+strconv.FormatInt(recentMs, 10)+`,"type":"agent_end"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "pi", "pi-end-conv", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("pi agent_end = (%+v, %v), want IDLE", got, ok)
	}

	// Shared <tool>-unknown.jsonl fallback filters by session_id for non-agy tools too.
	codexUnknown := filepath.Join(eventsDir, "codex-unknown.jsonl")
	if err := os.WriteFile(codexUnknown, []byte(
		`{"session_id":"cx-1","hook_event_name":"PreToolUse","tool_name":"shell","timestamp":"2026-12-01T14:59:50Z"}`+"\n"+
			`{"session_id":"cx-2","hook_event_name":"Stop","timestamp":"2026-12-01T14:59:55Z"}`+"\n",
	), 0o600); err != nil {
		t.Fatal(err)
	}
	got, ok = ReadNativeActivity(stateDir, "codex", "cx-1", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || got.StatusText != "运行 shell" {
		t.Fatalf("codex-unknown cx-1 = (%+v, %v)", got, ok)
	}
	got, ok = ReadNativeActivity(stateDir, "codex", "cx-2", now)
	if !ok || got.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("codex-unknown cx-2 = (%+v, %v)", got, ok)
	}
}
