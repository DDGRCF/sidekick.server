package runtime

import (
	"context"
	"errors"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func defaultTestConfig() *sidekickv1.SessionConfig {
	return &sidekickv1.SessionConfig{
		SessionId:               "s1",
		Model:                   "old-model",
		ThinkingLevel:           "medium",
		AvailableThinkingLevels: []string{"low", "medium", "high", "xhigh", "max"},
		AvailableModels: []*sidekickv1.ModelOption{
			{Id: "old-model", ThinkingLevels: []string{"low", "medium", "high"}},
			{Id: "new-model", ThinkingLevels: []string{"low", "medium", "high", "xhigh", "max"}},
		},
	}
}

func TestApplyAgentDefault(t *testing.T) {
	tests := []struct {
		name   string
		def    AgentDefault
		model  string
		level  string
		expect string
		noCall bool
	}{
		{name: "empty default is a no-op", def: AgentDefault{}, noCall: true},
		{name: "applies pair", def: AgentDefault{Model: "new-model", ThinkingLevel: "xhigh"}, model: "new-model", expect: "xhigh"},
		{name: "already matched is a no-op", def: AgentDefault{Model: "old-model", ThinkingLevel: "medium"}, noCall: true},
		{name: "clamps to target model", def: AgentDefault{Model: "old-model", ThinkingLevel: "max"}, model: "old-model", level: "high"},
		{name: "unknown model invalidates pair", def: AgentDefault{Model: "retired", ThinkingLevel: "max"}, noCall: true},
		{name: "model only", def: AgentDefault{Model: "new-model"}, model: "new-model"},
		{name: "model only already current", def: AgentDefault{Model: "old-model"}, noCall: true},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			sess := newRecordingSession(tc.level, nil)
			sess.cfg = defaultTestConfig()
			applyAgentDefault(context.Background(), sess, tc.def)
			if tc.noCall {
				if len(sess.setCalls) != 0 {
					t.Fatalf("expected no-op, got %+v", sess.setCalls)
				}
				return
			}
			if len(sess.setCalls) != 1 {
				t.Fatalf("expected one SetConfig, got %+v", sess.setCalls)
			}
			call := sess.setCalls[0]
			if call.GetModel() != tc.model {
				t.Fatalf("model = %q, want %q", call.GetModel(), tc.model)
			}
			if tc.expect != "" && call.GetThinkingLevel() != tc.expect {
				t.Fatalf("thinking = %q, want %q", call.GetThinkingLevel(), tc.expect)
			}
		})
	}
}

type failingDefaultSession struct{ *recordingSession }

func (f failingDefaultSession) SetConfig(context.Context, *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	return nil, errors.New("rejected")
}

func TestApplyAgentDefaultDoesNotPanicOnRejectedConfig(t *testing.T) {
	t.Helper()
	// A saved default must never prevent a fresh session from opening when an agent rejects it.
	applyAgentDefault(context.Background(), failingDefaultSession{newRecordingSession("medium", nil)}, AgentDefault{Model: "new-model", ThinkingLevel: "high"})
}
