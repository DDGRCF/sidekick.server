package runtime

import (
	"context"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// recordingSession captures SetConfig calls so start-level reconciliation can be asserted
// without spawning an agent.
type recordingSession struct {
	sessionBase
	setCalls []*sidekickv1.SetSessionConfigRequest
}

func (r *recordingSession) SetConfig(_ context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	r.setCalls = append(r.setCalls, req)
	return r.cfg, nil
}

func (r *recordingSession) SendPrompt(context.Context, string) error { return nil }
func (r *recordingSession) Compact(context.Context, string) error    { return nil }
func (r *recordingSession) Interrupt(context.Context) error          { return nil }
func (r *recordingSession) RespondRequest(context.Context, *sidekickv1.RespondRuntimeRequest) error {
	return nil
}
func (r *recordingSession) Close() error { return nil }

func newRecordingSession(level string, levels []string) *recordingSession {
	r := &recordingSession{}
	r.cfg = &sidekickv1.SessionConfig{
		SessionId:               "sess-1",
		Model:                   "m1",
		ThinkingLevel:           level,
		AvailableThinkingLevels: levels,
	}
	return r
}

func TestApplyStartThinkingLevel(t *testing.T) {
	levels := []string{"low", "medium", "high", "xhigh", "max"}

	tests := []struct {
		name     string
		override string
		current  string
		levels   []string
		resume   string
		expect   string
	}{
		{
			// An agent that already picked a level from its own config keeps it; the bridge does
			// not re-derive what the agent already decided.
			name:    "keeps agent-reported level without override",
			current: "medium", levels: levels,
		},
		{name: "override wins over agent value", override: "xhigh", current: "medium", levels: levels, expect: "xhigh"},
		{name: "skips when override equals current", override: "high", current: "high", levels: levels},
		{
			name:     "clamps override into supported range",
			override: "max", current: "low", levels: []string{"low", "medium", "high"}, expect: "high",
		},
		{name: "skips without advertised levels", override: "high", current: "medium"},
		{name: "skips resumed sessions", override: "xhigh", current: "medium", levels: levels, resume: "conv-9"},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			sess := newRecordingSession(tc.current, tc.levels)
			applyStartThinkingLevel(context.Background(), sess, StartSpec{
				Tool:                 "pi",
				Cwd:                  t.TempDir(),
				ResumeConvID:         tc.resume,
				DefaultThinkingLevel: tc.override,
			})
			if tc.expect == "" {
				if len(sess.setCalls) != 0 {
					t.Fatalf("expected no SetConfig, got %d", len(sess.setCalls))
				}
				return
			}
			if len(sess.setCalls) != 1 {
				t.Fatalf("expected exactly one SetConfig, got %d", len(sess.setCalls))
			}
			if got := sess.setCalls[0].GetThinkingLevel(); got != tc.expect {
				t.Fatalf("thinking level = %q, want %q", got, tc.expect)
			}
			if got := sess.setCalls[0].GetSessionId(); got != "sess-1" {
				t.Fatalf("session id = %q, want sess-1", got)
			}
		})
	}
}

// The bridge must not reach into the developer's real home directory when an agent already
// reported a level. This is what made two Pi fixtures hang earlier: a config-file read shadowed
// the fixture's own value and pushed a SetConfig the stub never answered.
func TestApplyStartThinkingLevelDoesNotReadHomeWhenAgentReported(t *testing.T) {
	t.Setenv("HOME", t.TempDir())
	sess := newRecordingSession("medium", []string{"off", "low", "medium", "high", "xhigh"})
	applyStartThinkingLevel(context.Background(), sess, StartSpec{Tool: "pi", Cwd: t.TempDir()})
	if len(sess.setCalls) != 0 {
		t.Fatalf("expected no SetConfig, got %d", len(sess.setCalls))
	}
}

// When the wire reports nothing but the tool advertises levels (the ACP/Claude shape), the agent's
// config file is the only remaining source.
func TestApplyStartThinkingLevelFallsBackToConfigFile(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	writeConfig(t, home, ".pi/agent/settings.json", `{"defaultThinkingLevel":"low"}`)

	sess := newRecordingSession("", []string{"off", "low", "medium", "high"})
	applyStartThinkingLevel(context.Background(), sess, StartSpec{Tool: "pi", Cwd: t.TempDir()})

	if len(sess.setCalls) != 1 {
		t.Fatalf("expected one SetConfig, got %d", len(sess.setCalls))
	}
	if got := sess.setCalls[0].GetThinkingLevel(); got != "low" {
		t.Fatalf("thinking level = %q, want low", got)
	}
}

func TestApplyStartThinkingLevelIgnoresNilSession(t *testing.T) {
	t.Helper()
	// Must not panic when a driver failed to produce a session.
	applyStartThinkingLevel(context.Background(), nil, StartSpec{DefaultThinkingLevel: "high"})
}
