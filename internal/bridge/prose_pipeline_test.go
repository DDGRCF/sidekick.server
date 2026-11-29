package bridge

import (
	"strings"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Simulates progressive terminal states of a devin turn and verifies the
// extraction → liveStreamState draft pipeline emits growing typewriter drafts,
// stays silent on idle screens, and closes when the turn commits.
func TestProseDraftPipeline(t *testing.T) {
	mkCapture := func(proseLines []string, status string) string {
		var b strings.Builder
		b.WriteString("❭ tell me a story\n\n")
		for _, l := range proseLines {
			b.WriteString(l + "\n")
		}
		if status != "" {
			b.WriteString("⠋⠀ " + status + "\n")
		}
		b.WriteString("────────────────────────────── title ─\n❭ Guide Devin while it works\n──────────────────────────────\n")
		return b.String()
	}
	draftOf := func(ansi string) *sidekickv1.StreamingDraft {
		tail := extractDevinProseTail(ansi)
		if tail.status == "" {
			return &sidekickv1.StreamingDraft{Active: false}
		}
		return &sidekickv1.StreamingDraft{Active: true, Text: tail.text, Status: tail.status}
	}

	ls := &liveStreamState{wantDraft: true, tool: "devin"}

	// 1. idle screen (no status) → extraction yields no active draft
	if d := draftOf(mkCapture([]string{"第一 段落 文本"}, "")); d.GetActive() {
		t.Fatal("idle screen must not produce an active draft")
	}

	// 2. active turn with growing prose → growing drafts
	steps := [][]string{
		{"第一 段落"},
		{"第一 段落 加长"},
		{"第一 段落 加长", "", "第二 段落"},
	}
	var lastText string
	emits := 0
	for _, step := range steps {
		if emit, out := ls.onAgentDraft(draftOf(mkCapture(step, "Thinking · 10s (esc twice to interrupt)"))); emit && out != nil {
			emits++
			lastText = out.GetText()
		}
	}
	if emits < 2 {
		t.Fatalf("expected growing drafts, got %d emits", emits)
	}
	if !strings.Contains(lastText, "第二 段落") {
		t.Fatalf("final draft missing second paragraph: %q", lastText)
	}

	// 3. duplicate capture → suppressed
	if emit, _ := ls.onAgentDraft(draftOf(mkCapture(steps[2], "Thinking · 10s (esc twice to interrupt)"))); emit {
		t.Fatal("duplicate draft must be suppressed")
	}

	// 4. committed final text closes the draft
	msg := &sidekickv1.Message{
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: lastText}}}},
	}
	emit, out := ls.onCommittedMessage(msg)
	if !emit || out == nil || out.GetActive() {
		t.Fatalf("commit must close the draft, emit=%v out=%v", emit, out)
	}
}
