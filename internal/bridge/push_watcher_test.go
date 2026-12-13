package bridge

import (
	"context"
	"sync"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

type fakePushSession struct {
	mu       sync.Mutex
	id       string
	tool     string
	running  bool
	activity sidekickv1.SessionActivity
	pending  []*sidekickv1.RuntimeRequest
}

func (f *fakePushSession) ID() string   { return f.id }
func (f *fakePushSession) Tool() string { return f.tool }
func (f *fakePushSession) Cwd() string  { return "/tmp" }
func (f *fakePushSession) ProtoSession() *sidekickv1.Session {
	f.mu.Lock()
	defer f.mu.Unlock()
	return &sidekickv1.Session{Id: f.id, Tool: f.tool, Live: true, Activity: f.activity}
}
func (f *fakePushSession) Config() *sidekickv1.SessionConfig {
	f.mu.Lock()
	defer f.mu.Unlock()
	return &sidekickv1.SessionConfig{SessionId: f.id, IsRunning: f.running}
}
func (f *fakePushSession) SetConfig(context.Context, *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	return nil, nil
}
func (f *fakePushSession) SendPrompt(context.Context, string) error { return nil }
func (f *fakePushSession) Compact(context.Context, string) error    { return nil }
func (f *fakePushSession) Interrupt(context.Context) error          { return nil }
func (f *fakePushSession) RespondRequest(context.Context, *sidekickv1.RespondRuntimeRequest) error {
	return nil
}
func (f *fakePushSession) Messages(uint64, uint32) []*sidekickv1.Message { return nil }
func (f *fakePushSession) MessagesPage(uint64, uint64, uint32) ([]*sidekickv1.Message, bool, uint64) {
	return nil, false, 0
}
func (f *fakePushSession) PendingRequests() []*sidekickv1.RuntimeRequest {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]*sidekickv1.RuntimeRequest(nil), f.pending...)
}
func (f *fakePushSession) LatestUserSeq() uint64 { return 0 }
func (f *fakePushSession) SubscribeWindow(context.Context, uint64, uint32, bool) <-chan runtime.Event {
	ch := make(chan runtime.Event)
	close(ch)
	return ch
}
func (f *fakePushSession) Close() error { return nil }

func TestPushWatcherDetectsApprovalCompletionAndError(t *testing.T) {
	fs := &fakePushSession{
		id:       "codex-1",
		tool:     "codex",
		running:  true,
		activity: sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING,
	}

	var events []string
	w := &PushWatcher{
		ListSessions: func() []runtime.Session {
			return []runtime.Session{fs}
		},
		Notify: func(_ context.Context, kind, sid, tool string) error {
			events = append(events, kind+":"+sid+":"+tool)
			return nil
		},
	}

	// Initial poll seeds state without firing stale notifications.
	w.PollOnce(context.Background())
	if len(events) != 0 {
		t.Fatalf("expected 0 initial events, got %v", events)
	}

	// New approval request appears.
	fs.mu.Lock()
	fs.pending = []*sidekickv1.RuntimeRequest{{
		RequestId: "req-1",
		Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
	}}
	fs.mu.Unlock()
	w.PollOnce(context.Background())
	// Polling again does not duplicate the same approval.
	w.PollOnce(context.Background())

	// Approval cleared and turn finishes.
	fs.mu.Lock()
	fs.pending = nil
	fs.running = false
	fs.activity = sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE
	fs.mu.Unlock()
	w.PollOnce(context.Background())

	// Session enters error.
	fs.mu.Lock()
	fs.activity = sidekickv1.SessionActivity_SESSION_ACTIVITY_ERROR
	fs.mu.Unlock()
	w.PollOnce(context.Background())

	want := []string{
		"approval:codex-1:codex",
		"turn_completed:codex-1:codex",
		"error:codex-1:codex",
	}
	if len(events) != len(want) {
		t.Fatalf("events = %v, want %v", events, want)
	}
	for i := range want {
		if events[i] != want[i] {
			t.Fatalf("event[%d] = %q, want %q", i, events[i], want[i])
		}
	}
}
