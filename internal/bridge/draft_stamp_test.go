package bridge

import (
	"context"
	"strconv"
	"sync"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

// A draft that arrives before any message event (first turn after a reconnect, or
// the "thinking" draft sent straight from an Input request) used to be emitted
// with Revision=0 and an empty TurnId. The phone drops unstamped drafts, so the
// streaming bubble silently disappeared until some message event created the
// sequence state.
// newTestRemoteHandler builds a handler that records everything it sends.
func newTestRemoteHandler(t *testing.T) (*RemoteHandler, *recordingSender) {
	t.Helper()
	rec := &recordingSender{}
	svc := &Service{Cfg: config.BridgeConfig{}}
	h := NewRemoteHandler(svc, "test-bridge", rec.send)
	return h, rec
}

// recordingSender captures frames for assertions.
type recordingSender struct {
	mu   sync.Mutex
	sent []*sidekickv1.Frame
}

func (r *recordingSender) send(_ context.Context, _ string, frame *sidekickv1.Frame) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.sent = append(r.sent, frame)
	return nil
}

// drainDrafts returns only the StreamingDraft events, skipping replies (the Hello
// reply is sent through the same sender).
func drainDrafts(r *recordingSender) []*sidekickv1.StreamingDraft {
	var out []*sidekickv1.StreamingDraft
	for _, f := range r.drain() {
		if d := f.GetEvent().GetDraft(); d != nil {
			out = append(out, d)
		}
	}
	return out
}

func (r *recordingSender) drain() []*sidekickv1.Frame {
	r.mu.Lock()
	defer r.mu.Unlock()
	out := r.sent
	r.sent = nil
	return out
}

func TestSendDraftEventStampsDraftWithoutPriorMessage(t *testing.T) {
	h, rec := newTestRemoteHandler(t)
	const peerID = "peer-1"
	const sid = "codex abc 12345678"
	announceChatIdentity(context.Background(), t, h, peerID)

	h.sendDraftEvent(context.Background(), peerID, sid, &sidekickv1.StreamingDraft{
		Active: true,
		Text:   "partial",
	})

	drafts := drainDrafts(rec)
	if len(drafts) != 1 {
		t.Fatalf("sent %d drafts, want 1", len(drafts))
	}
	draft := drafts[0]
	if draft == nil {
		t.Fatal("expected a draft event")
	}
	if draft.GetRevision() == 0 {
		t.Fatal("draft must carry a non-zero revision, otherwise the phone drops it")
	}
	if draft.GetTurnId() == "" {
		t.Fatal("draft must carry a turn id")
	}
}

// The revision sequence must keep increasing for the same peer+session so the
// phone's stale-drop check still works after the lazy creation above.
func TestSendDraftEventKeepsMonotonicRevisions(t *testing.T) {
	h, rec := newTestRemoteHandler(t)
	const peerID = "peer-1"
	const sid = "codex abc 12345678"
	announceChatIdentity(context.Background(), t, h, peerID)

	h.sendDraftEvent(context.Background(), peerID, sid, &sidekickv1.StreamingDraft{Active: true, Text: "a"})
	h.sendDraftEvent(context.Background(), peerID, sid, &sidekickv1.StreamingDraft{Active: true, Text: "ab"})
	h.sendDraftEvent(context.Background(), peerID, sid, &sidekickv1.StreamingDraft{Active: false})

	drafts := drainDrafts(rec)
	if len(drafts) != 3 {
		t.Fatalf("sent %d drafts, want 3", len(drafts))
	}
	var prev uint64
	var turn string
	for i, d := range drafts {
		if d.GetRevision() <= prev {
			t.Fatalf("draft %d revision %d did not advance past %d", i, d.GetRevision(), prev)
		}
		prev = d.GetRevision()
		if turn == "" {
			turn = d.GetTurnId()
		} else if d.GetTurnId() != turn {
			t.Fatalf("draft %d turn id %q changed within one turn (want %q)", i, d.GetTurnId(), turn)
		}
	}
}

// The prompt that triggers a "thinking" draft has not been committed yet, so the
// turn has to be opened before the draft is emitted. Otherwise the draft carried
// the previous turn's id and the phone dropped it as belonging to an answered
// prompt.
func TestBeginPromptStreamingOpensTurnBeforeDraft(t *testing.T) {
	h, rec := newTestRemoteHandler(t)
	const peerID = "peer-1"
	const sid = "codex abc 12345678"
	announceChatIdentity(context.Background(), t, h, peerID)

	ls := &liveStreamState{wantDraft: true, tool: "codex"}
	h.mu.Lock()
	h.subs[subKey{peerID: peerID, sessionID: sid}] = &subEntry{stream: ls, done: make(chan struct{})}
	h.mu.Unlock()

	h.beginPromptStreaming(context.Background(), sid, "hello")

	drafts := drainDrafts(rec)
	if len(drafts) == 0 {
		t.Fatal("expected a thinking draft")
	}
	draft := drafts[0]
	if draft.GetTurnId() == "" || draft.GetRevision() == 0 {
		t.Fatalf("thinking draft is unstamped: turn=%q rev=%d", draft.GetTurnId(), draft.GetRevision())
	}

	// The user message then commits with the seq the phone will compare against.
	// The draft's turn id has to be the seq the phone sees for that prompt.
	turn, err := strconv.ParseUint(draft.GetTurnId(), 10, 64)
	if err != nil {
		t.Fatalf("turn id %q is not numeric: %v", draft.GetTurnId(), err)
	}
	if turn == 0 {
		t.Fatal("turn id must be a positive seq")
	}
}

type stubResubscribeRPCSession struct {
	id    string
	msgs  []*sidekickv1.Message
	cfg   *sidekickv1.SessionConfig
	draft *sidekickv1.StreamingDraft
}

func (s *stubResubscribeRPCSession) ID() string   { return s.id }
func (s *stubResubscribeRPCSession) Tool() string { return "codex" }
func (s *stubResubscribeRPCSession) Cwd() string  { return "/tmp" }
func (s *stubResubscribeRPCSession) ProtoSession() *sidekickv1.Session {
	return &sidekickv1.Session{Id: s.id}
}
func (s *stubResubscribeRPCSession) Config() *sidekickv1.SessionConfig { return s.cfg }
func (s *stubResubscribeRPCSession) SetConfig(context.Context, *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	return s.cfg, nil
}
func (s *stubResubscribeRPCSession) SendPrompt(context.Context, string) error { return nil }
func (s *stubResubscribeRPCSession) Compact(context.Context, string) error    { return nil }
func (s *stubResubscribeRPCSession) Interrupt(context.Context) error          { return nil }
func (s *stubResubscribeRPCSession) RespondRequest(context.Context, *sidekickv1.RespondRuntimeRequest) error {
	return nil
}
func (s *stubResubscribeRPCSession) Messages(uint64, uint32) []*sidekickv1.Message { return s.msgs }
func (s *stubResubscribeRPCSession) MessagesPage(uint64, uint64, uint32) ([]*sidekickv1.Message, bool, uint64) {
	var latest uint64
	if len(s.msgs) > 0 {
		latest = s.msgs[len(s.msgs)-1].GetSeq()
	}
	return s.msgs, false, latest
}
func (s *stubResubscribeRPCSession) PendingRequests() []*sidekickv1.RuntimeRequest { return nil }
func (s *stubResubscribeRPCSession) Close() error                                  { return nil }
func (s *stubResubscribeRPCSession) LatestUserSeq() uint64 {
	for i := len(s.msgs) - 1; i >= 0; i-- {
		if s.msgs[i].GetRole() == sidekickv1.Role_ROLE_USER {
			return s.msgs[i].Seq
		}
	}
	return 0
}
func (s *stubResubscribeRPCSession) SubscribeWindow(ctx context.Context, afterSeq uint64, _ uint32, _ bool) <-chan runtime.Event {
	ch := make(chan runtime.Event, 8)
	if s.cfg != nil {
		ch <- runtime.Event{Config: s.cfg}
	}
	for _, m := range s.msgs {
		if m.GetSeq() > afterSeq {
			ch <- runtime.Event{Message: m}
		}
	}
	if s.draft != nil && s.draft.Active {
		ch <- runtime.Event{Draft: s.draft}
	}
	go func() {
		<-ctx.Done()
		close(ch)
	}()
	return ch
}

// Re-entering a running RPC session subscribes with afterSeq equal to the last
// cached message, so no ROLE_USER message is replayed before the live draft.
// Without seeding turnID from the runtime's latest user seq, sendDraftEvent
// stamped turnID=eventSeq+1 (e.g. "2") or an older turn id, causing the phone
// to drop the replayed "thinking..." draft as stale.
func TestStreamRPCSessionResubscribeStampsCurrentUserTurn(t *testing.T) {
	h, rec := newTestRemoteHandler(t)
	const peerID = "peer-1"
	const sid = "codex abc 12345678"
	announceChatIdentity(context.Background(), t, h, peerID)

	// Simulate stale turn state left over from an earlier turn before notify-only downgrade.
	h.mu.Lock()
	h.seqState[subKey{peerID: peerID, sessionID: sid}] = &chatSeqState{
		eventSeq: 4,
		turnID:   "3",
		draftRev: 9,
	}
	h.mu.Unlock()

	rtSess := &stubResubscribeRPCSession{
		id: sid,
		msgs: []*sidekickv1.Message{
			{Seq: 3, Role: sidekickv1.Role_ROLE_USER},
			{Seq: 15, Role: sidekickv1.Role_ROLE_USER},
			{Seq: 16, Role: sidekickv1.Role_ROLE_ASSISTANT},
		},
		cfg: &sidekickv1.SessionConfig{IsRunning: true, Model: "gpt-5"},
		draft: &sidekickv1.StreamingDraft{
			Active: true,
			Status: "思考中…",
			Model:  "gpt-5",
		},
	}

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() {
		defer close(done)
		h.streamRPCSession(ctx, peerID, sid, rtSess, 16, false, 0)
	}()

	deadline := time.Now().Add(2 * time.Second)
	var drafts []*sidekickv1.StreamingDraft
	for time.Now().Before(deadline) {
		drafts = append(drafts, drainDrafts(rec)...)
		if len(drafts) > 0 {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	<-done

	if len(drafts) != 1 {
		t.Fatalf("got %d replayed drafts, want 1", len(drafts))
	}
	d := drafts[0]
	if !d.GetActive() || d.GetStatus() != "思考中…" {
		t.Fatalf("unexpected replayed draft: active=%v status=%q", d.GetActive(), d.GetStatus())
	}
	if d.GetTurnId() != "15" {
		t.Fatalf("replayed draft turn_id=%q, want %q (latest user seq)", d.GetTurnId(), "15")
	}
	if d.GetRevision() != 1 {
		t.Fatalf("replayed draft revision=%d, want 1 after advancing turn", d.GetRevision())
	}
}
