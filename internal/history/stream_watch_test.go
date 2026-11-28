package history

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestAntigravityWatchEmitsInPlaceStepUpdates(t *testing.T) {
	root := t.TempDir()
	convID := "conv-stream-1"
	tdir := filepath.Join(root, "brain", convID, ".system_generated", "logs")
	if err := os.MkdirAll(tdir, 0o755); err != nil {
		t.Fatal(err)
	}
	tpath := filepath.Join(tdir, "transcript.jsonl")
	initial := `{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>hello</USER_REQUEST>","created_at":"2026-11-26T10:00:00Z"}` + "\n" +
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","model":"gemini","content":"First chunk","created_at":"2026-11-26T10:00:01Z"}` + "\n"
	if err := os.WriteFile(tpath, []byte(initial), 0o600); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	p := AntigravityParser{}
	ch, err := p.Watch(ctx, Handle{Provider: "antigravity", ConversationID: convID, Path: tpath})
	if err != nil {
		t.Fatal(err)
	}

	// Simulate in-place growth of step 1 (same seq = 2) with appended text + tool call status transition.
	updated := `{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>hello</USER_REQUEST>","created_at":"2026-11-26T10:00:00Z"}` + "\n" +
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","model":"gemini","content":"First chunk and second chunk complete.","created_at":"2026-11-26T10:00:01Z"}` + "\n"
	if err := os.WriteFile(tpath, []byte(updated), 0o600); err != nil {
		t.Fatal(err)
	}

	select {
	case ev := <-ch:
		if ev.Reset || ev.Message == nil {
			t.Fatalf("expected updated message event (no reset), got %+v", ev)
		}
		if ev.Message.Seq != 2 || ev.Message.Parts[0].GetText().GetText() != "First chunk and second chunk complete." {
			t.Fatalf("unexpected in-place updated message: %+v", ev.Message)
		}
	case <-ctx.Done():
		t.Fatal("timed out waiting for in-place message update")
	}
}
