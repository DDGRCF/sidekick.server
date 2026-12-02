package bridge

import (
	"os"
	"strings"
	"testing"
)

func TestExtractDevinProseTailRealCapture(t *testing.T) {
	data, err := os.ReadFile("testdata/devin_capture.txt")
	if err != nil {
		t.Skip("fixture missing")
	}
	got := extractDevinProseTail(string(data))
	t.Logf("status=%q", got.status)
	t.Logf("text len=%d preview=%q", len(got.text), got.text[:min(200, len(got.text))])
	// this capture is mid-thinking of turn 2: the turn-2 prose is empty, but turn-1 story text may appear
	if got.status == "" || !strings.Contains(got.status, "Thinking") {
		t.Fatalf("expected Thinking status, got %q", got.status)
	}
	// must not contain chrome
	for _, bad := range []string{"❭", "─", "esc twice", "SWE-2.1"} {
		if strings.Contains(got.text, bad) {
			t.Fatalf("text contains chrome %q: %q", bad, got.text)
		}
	}
}

func TestExtractAntigravityLiveStatus(t *testing.T) {
	runningScreen := "○ Thought for 1m 10s\n" +
		"● Explored 2 files\n" +
		"⣾  Running command... 1s\n" +
		"└ Tip: You can switch conversations with /resume.\n" +
		"────────────────────────────────────────────\n" +
		">\n" +
		"────────────────────────────────────────────\n" +
		"esc to cancel   accept-edits · Gemini 4 Neon\n"
	if got := extractAntigravityLiveStatus(runningScreen); got != "Running command... 1s" {
		t.Fatalf("expected Running command... 1s, got %q", got)
	}

	writingScreen := "⠋ Writing response...\n" +
		"────────────────────────────────────────────\n" +
		">\n" +
		"────────────────────────────────────────────\n" +
		"esc to cancel   accept-edits\n"
	if got := extractAntigravityLiveStatus(writingScreen); got != "Writing response..." {
		t.Fatalf("expected Writing response..., got %q", got)
	}

	readingScreen := "⠙ Reading SessionScreen.kt...\n" +
		"────────────────────────────────────────────\n" +
		">\n" +
		"────────────────────────────────────────────\n" +
		"esc to interrupt\n"
	if got := extractAntigravityLiveStatus(readingScreen); got != "Reading SessionScreen.kt..." {
		t.Fatalf("expected Reading SessionScreen.kt..., got %q", got)
	}

	idleScreen := "● Done updating UI.\n" +
		"────────────────────────────────────────────\n" +
		"> 修复一下\n" +
		"────────────────────────────────────────────\n" +
		"  accept-edits · Orchestrator\n"
	if got := extractAntigravityLiveStatus(idleScreen); got != "" {
		t.Fatalf("expected empty status on idle agy screen, got %q", got)
	}

	idleModelDialog := "● Done updating UI.\n" +
		"Select model:\n" +
		"  › gemini-4-neon\n" +
		"Enter to select · Esc to cancel\n"
	if got := extractAntigravityLiveStatus(idleModelDialog); got != "" {
		t.Fatalf("expected empty status on idle agy model dialog, got %q", got)
	}
}
