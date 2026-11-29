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

func min(a, b int) int {
	if a < b {
		return a
	}
	return b
}
