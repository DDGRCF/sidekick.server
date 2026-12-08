package runtime

import (
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestSessionBaseCurrentModel(t *testing.T) {
	var s sessionBase
	if got := s.currentModel(); got != "" {
		t.Fatalf("nil config model = %q, want empty", got)
	}
	s.cfg = &sidekickv1.SessionConfig{Model: "test-model"}
	if got := s.currentModel(); got != "test-model" {
		t.Fatalf("model = %q, want test-model", got)
	}
}
