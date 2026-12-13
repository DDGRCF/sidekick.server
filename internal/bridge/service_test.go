package bridge

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/history"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

type fakeMux struct {
	sessions map[string]mux.Session
	startErr error
}

func (f *fakeMux) Name() string { return "tmux" }
func (f *fakeMux) List(_ context.Context) ([]mux.Session, error) {
	var out []mux.Session
	for _, s := range f.sessions {
		out = append(out, s)
	}
	return out, nil
}
func (f *fakeMux) Start(_ context.Context, spec mux.StartSpec) (mux.Session, error) {
	if f.startErr != nil {
		return mux.Session{}, f.startErr
	}
	s := mux.Session{ID: spec.SID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX}
	if f.sessions == nil {
		f.sessions = map[string]mux.Session{}
	}
	f.sessions[spec.SID] = s
	return s, nil
}
func (f *fakeMux) Capture(_ context.Context, id string, _ int) (mux.ScreenCapture, error) {
	if _, ok := f.sessions[id]; !ok {
		return mux.ScreenCapture{}, mux.ErrNotFound
	}
	return mux.ScreenCapture{ANSI: []byte("ok")}, nil
}
func (f *fakeMux) Input(_ context.Context, id, _ string, _, _ bool) error {
	if _, ok := f.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	return nil
}
func (f *fakeMux) Keys(_ context.Context, id string, _ []sidekickv1.Key) error {
	if _, ok := f.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	return nil
}
func (f *fakeMux) Stop(_ context.Context, id string) error {
	delete(f.sessions, id)
	return nil
}

func TestWorkspaceForbiddenAndAudit(t *testing.T) {
	tmp := t.TempDir()
	allowed := filepath.Join(tmp, "allowed")
	outside := filepath.Join(tmp, "outside")
	if err := os.MkdirAll(allowed, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(outside, 0o755); err != nil {
		t.Fatal(err)
	}
	auditPath := filepath.Join(tmp, "audit.jsonl")

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{allowed}
	cfg.AuditLog = auditPath
	cfg.StateDir = filepath.Join(tmp, "state")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.Tmux = &fakeMux{}
	svc.Zellij = nil

	_, err = svc.StartSession(context.Background(), "dev-1", "codex", outside, "", "")
	var be *Error
	if !errors.As(err, &be) || be.Code != sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN {
		t.Fatalf("expected FORBIDDEN, got %v", err)
	}
	data, err := os.ReadFile(auditPath)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(data), `"allowed":false`) {
		t.Fatalf("expected denied audit record, got %s", string(data))
	}
}

func TestSocketServerStatusAndList(t *testing.T) {
	tmp := t.TempDir()
	cfg := config.DefaultBridgeConfig()
	cfg.StateDir = filepath.Join(tmp, "state")
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	svc.Tmux = &fakeMux{
		sessions: map[string]mux.Session{
			"codex 59bb842411d": {ID: "codex 59bb842411d", Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
	}
	svc.Zellij = nil

	sock := filepath.Join(tmp, "bridge.sock")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	srv := NewSocketServer(svc, sock, nil, cancel)
	errCh := make(chan error, 1)
	go func() {
		errCh <- srv.ListenAndServe(ctx)
	}()

	var resp ControlResponse
	for i := 0; i < 40; i++ {
		resp, err = CallSocket(sock, ControlRequest{Cmd: "sessions"})
		if err == nil {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if err != nil {
		t.Fatalf("CallSocket failed: %v", err)
	}
	if !resp.OK || len(resp.Sessions) != 1 || resp.Sessions[0].Id != "codex 59bb842411d" {
		t.Fatalf("unexpected response: %+v", resp)
	}
	cancel()
	if err := <-errCh; err != nil {
		t.Fatalf("ListenAndServe err: %v", err)
	}
}

func TestDedupeConversationSessions(t *testing.T) {
	mk := func(id, tool, conv string, backend sidekickv1.Backend, attached bool, actMs int64) *sidekickv1.Session {
		s := &sidekickv1.Session{
			Id:                 id,
			Tool:               tool,
			Backend:            backend,
			AttachedLocally:    attached,
			LastActivityUnixMs: actMs,
		}
		if conv != "" {
			s.Conversation = &sidekickv1.Conversation{Id: conv, Provider: tool, Resumable: true}
		}
		return s
	}

	t.Run("duplicates collapse to owner", func(t *testing.T) {
		in := []*sidekickv1.Session{
			mk("devin aaaa 1111", "devin", "conv-1", sidekickv1.Backend_BACKEND_ZELLIJ, false, 1000),
			mk("devin aaaa 2222", "devin", "conv-1", sidekickv1.Backend_BACKEND_ZELLIJ, true, 500),
			mk("devin aaaa 3333", "devin", "conv-2", sidekickv1.Backend_BACKEND_ZELLIJ, false, 900),
		}
		out := dedupeConversationSessions(in)
		if len(out) != 2 {
			t.Fatalf("expected 2 sessions after dedupe, got %d", len(out))
		}
		for _, s := range out {
			if s.Id == "devin aaaa 1111" {
				t.Fatalf("non-owner duplicate survived: %+v", s)
			}
		}
	})

	t.Run("rpc beats mux", func(t *testing.T) {
		in := []*sidekickv1.Session{
			mk("devin aaaa 1111", "devin", "conv-1", sidekickv1.Backend_BACKEND_ZELLIJ, true, 1000),
			mk("devin aaaa 2222", "devin", "conv-1", sidekickv1.Backend_BACKEND_RPC, false, 100),
		}
		out := dedupeConversationSessions(in)
		if len(out) != 1 || out[0].Backend != sidekickv1.Backend_BACKEND_RPC {
			t.Fatalf("rpc owner must win, got %+v", out)
		}
	})

	t.Run("different conversations untouched", func(t *testing.T) {
		in := []*sidekickv1.Session{
			mk("devin aaaa 1111", "devin", "conv-1", sidekickv1.Backend_BACKEND_ZELLIJ, false, 1000),
			mk("devin aaaa 2222", "devin", "conv-2", sidekickv1.Backend_BACKEND_ZELLIJ, false, 500),
			mk("codex aaaa 3333", "codex", "conv-1", sidekickv1.Backend_BACKEND_TMUX, false, 300),
		}
		out := dedupeConversationSessions(in)
		if len(out) != 3 {
			t.Fatalf("distinct conversations must survive, got %d", len(out))
		}
	})

	t.Run("no conversation untouched", func(t *testing.T) {
		in := []*sidekickv1.Session{
			mk("devin aaaa 1111", "devin", "", sidekickv1.Backend_BACKEND_ZELLIJ, false, 1000),
			mk("devin aaaa 2222", "devin", "", sidekickv1.Backend_BACKEND_ZELLIJ, false, 500),
		}
		out := dedupeConversationSessions(in)
		if len(out) != 2 {
			t.Fatalf("unbound sessions must survive, got %d", len(out))
		}
	})
}

func TestResolveInputTargetReroutesToOwner(t *testing.T) {
	tmp := t.TempDir()
	allowed := filepath.Join(tmp, "allowed")
	if err := os.MkdirAll(allowed, 0o755); err != nil {
		t.Fatal(err)
	}
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{allowed}
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")
	cfg.StateDir = filepath.Join(tmp, "state")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	ownerSID, err := sid.SID("devin", allowed, "11111111")
	if err != nil {
		t.Fatal(err)
	}
	dupSID, err := sid.SID("devin", allowed, "22222222")
	if err != nil {
		t.Fatal(err)
	}
	owner := mux.Session{ID: ownerSID, Tool: "devin", Backend: sidekickv1.Backend_BACKEND_TMUX, AttachedLocally: true, LastActivityUnixMs: 1000}
	dup := mux.Session{ID: dupSID, Tool: "devin", Backend: sidekickv1.Backend_BACKEND_TMUX, AttachedLocally: false, LastActivityUnixMs: 500}
	fm := &fakeMux{sessions: map[string]mux.Session{owner.ID: owner, dup.ID: dup}}
	svc.Tmux = fm
	svc.Zellij = nil

	// Bind both mux sessions to the same conversation via state records.
	for _, it := range []struct {
		id  string
		iid string
	}{{owner.ID, "11111111"}, {dup.ID, "22222222"}} {
		rec := state.Record{
			Key:        it.id,
			Tool:       "devin",
			Cwd:        allowed,
			InstanceID: it.iid,
			Conversation: &state.Conversation{
				ID:        "conv-x",
				Provider:  "devin",
				Resumable: true,
			},
		}
		if err := state.Save(cfg.StateDir, rec); err != nil {
			t.Fatal(err)
		}
	}

	// ListSessions must hide the duplicate.
	list, err := svc.ListSessions(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	if len(list) != 1 || list[0].Id != owner.ID {
		ids := []string{}
		for _, s := range list {
			ids = append(ids, s.Id)
		}
		t.Fatalf("expected only owner %q listed, got %v", owner.ID, ids)
	}

	// Input addressed at the hidden duplicate must land in the owner.
	if err := svc.Input(context.Background(), "dev-1", dup.ID, "hello", true); err != nil {
		t.Fatalf("input reroute: %v", err)
	}
	if got := svc.resolveInputTarget(context.Background(), dup.ID); got != owner.ID {
		t.Fatalf("resolveInputTarget(%q) = %q, want owner %q", dup.ID, got, owner.ID)
	}
	// Owner input stays put.
	if got := svc.resolveInputTarget(context.Background(), owner.ID); got != owner.ID {
		t.Fatalf("owner input must not reroute: %q", got)
	}
}

func TestOwnerScoreRecencyParticipates(t *testing.T) {
	nowMs := time.Now().UnixMilli()
	recent := &sidekickv1.Session{LastActivityUnixMs: nowMs}
	stale := &sidekickv1.Session{LastActivityUnixMs: nowMs - 60_000}
	if ownerScore(recent) <= ownerScore(stale) {
		t.Fatalf("recency must break ties: recent=%d stale=%d", ownerScore(recent), ownerScore(stale))
	}
	// structural signals dominate recency regardless of timing
	attached := &sidekickv1.Session{AttachedLocally: true, LastActivityUnixMs: 1}
	freshPlain := &sidekickv1.Session{LastActivityUnixMs: nowMs}
	if ownerScore(attached) <= ownerScore(freshPlain) {
		t.Fatal("attached-locally must outweigh recency")
	}
}

func TestEnrichActivityFromAntigravityTranscript(t *testing.T) {
	stateDir := t.TempDir()
	agyRoot := t.TempDir()
	eventsDir := filepath.Join(stateDir, "events")
	if err := os.MkdirAll(eventsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	convID := "agy-live-1"
	tpath := filepath.Join(agyRoot, "brain", convID, ".system_generated", "logs", "transcript.jsonl")
	if err := os.MkdirAll(filepath.Dir(tpath), 0o755); err != nil {
		t.Fatal(err)
	}

	// Hook event says generic PostInvocation ("执行工具中…"), while transcript shows edit_file still running.
	nowISO := time.Now().UTC().Format(time.RFC3339)
	eventLine := `{"conversationId":"` + convID + `","hookEventName":"PostInvocation","timestamp":"` + nowISO + `"}` + "\n"
	if err := os.WriteFile(filepath.Join(eventsDir, "agy-unknown.jsonl"), []byte(eventLine), 0o600); err != nil {
		t.Fatal(err)
	}
	transcriptLines := strings.Join([]string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"` + nowISO + `","content":"<USER_REQUEST>\nUpdate file\n</USER_REQUEST>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"` + nowISO + `","model":"gemini-3-pro","tool_calls":[{"name":"edit_file","args":{"Path":"main.go"}}]}`,
	}, "\n") + "\n"
	if err := os.WriteFile(tpath, []byte(transcriptLines), 0o600); err != nil {
		t.Fatal(err)
	}

	svc := &Service{
		StateDir: stateDir,
		History: history.NewRegistry(map[string]history.ToolCfg{
			"antigravity": {Root: agyRoot},
		}),
	}
	ps := &sidekickv1.Session{
		Id:   "agy:1",
		Tool: "agy",
		Conversation: &sidekickv1.Conversation{
			Id:       convID,
			Provider: "antigravity",
		},
		Activity: sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE,
	}
	act, actOk := state.ReadNativeActivity(stateDir, ps.Tool, convID, time.Now())
	if !actOk || act.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("native PostInvocation act = (%+v, %v), want WORKING", act, actOk)
	}
	ps.Activity = act.Activity
	ps.StatusText = act.StatusText
	ps.ActivitySinceUnixMs = act.UpdatedMs
	svc.enrichActivityFromTranscript(context.Background(), ps, act, actOk, time.Now())
	if ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || ps.StatusText != "正在运行 edit_file…" {
		t.Fatalf("enriched session = (%v, %q), want WORKING / 正在运行 edit_file…", ps.Activity, ps.StatusText)
	}
}

func TestListSessionsReadsManagedPiControlEvents(t *testing.T) {
	stateDir := t.TempDir()
	ctrlDir := t.TempDir()
	ctrlPath := filepath.Join(ctrlDir, "pi-ctrl.json")
	if err := os.WriteFile(ctrlPath, []byte(`{"id":"pi-conv-1"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	eventsPath := filepath.Join(ctrlDir, "pi-ctrl.events.jsonl")
	recentMs := time.Now().UnixMilli()
	evLine := `{"ts":` + strconv.FormatInt(recentMs, 10) + `,"type":"tool_execution_start","toolName":"bash"}` + "\n"
	if err := os.WriteFile(eventsPath, []byte(evLine), 0o600); err != nil {
		t.Fatal(err)
	}

	piSid, err := sid.SID("pi", "/repo", "10")
	if err != nil {
		t.Fatal(err)
	}
	muxImpl := &fakeMux{sessions: map[string]mux.Session{
		piSid: {
			ID:                 piSid,
			Tool:               "pi",
			Backend:            sidekickv1.Backend_BACKEND_TMUX,
			LastActivityUnixMs: recentMs,
		},
	}}
	if err := state.Save(stateDir, state.Record{
		Key:        piSid,
		Tool:       "pi",
		Cwd:        "/repo",
		InstanceID: "10",
		Conversation: &state.Conversation{
			ID:       "pi-conv-1",
			Provider: "pi",
			Data:     map[string]any{"control": ctrlPath},
		},
	}); err != nil {
		t.Fatal(err)
	}

	svc := &Service{
		StateDir: stateDir,
		Tmux:     muxImpl,
	}
	list := svc.listSessionsRaw(context.Background())
	if len(list) != 1 {
		t.Fatalf("list len = %d, want 1", len(list))
	}
	if list[0].Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || list[0].StatusText != "运行 bash" {
		t.Fatalf("pi managed activity = (%v, %q), want WORKING / 运行 bash", list[0].Activity, list[0].StatusText)
	}
}

func TestEnrichActivityClearsPostInvocationWhenFinalProseReplyExists(t *testing.T) {
	stateDir := t.TempDir()
	agyRoot := t.TempDir()
	eventsDir := filepath.Join(stateDir, "events")
	if err := os.MkdirAll(eventsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	convID := "agy-done-1"
	tpath := filepath.Join(agyRoot, "brain", convID, ".system_generated", "logs", "transcript.jsonl")
	if err := os.MkdirAll(filepath.Dir(tpath), 0o755); err != nil {
		t.Fatal(err)
	}

	now := time.Now().UTC()
	nowISO := now.Format(time.RFC3339)
	eventLine := `{"conversationId":"` + convID + `","hookEventName":"PostInvocation","timestamp":"` + nowISO + `"}` + "\n"
	if err := os.WriteFile(filepath.Join(eventsDir, "agy-unknown.jsonl"), []byte(eventLine), 0o600); err != nil {
		t.Fatal(err)
	}
	transcriptLines := strings.Join([]string{
		`{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"` + nowISO + `","content":"<USER_REQUEST>\nDone check\n</USER_REQUEST>"}`,
		`{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"` + nowISO + `","model":"gemini-3-pro","content":"已完成全部修改。"}`,
	}, "\n") + "\n"
	if err := os.WriteFile(tpath, []byte(transcriptLines), 0o600); err != nil {
		t.Fatal(err)
	}

	svc := &Service{
		StateDir: stateDir,
		History: history.NewRegistry(map[string]history.ToolCfg{
			"antigravity": {Root: agyRoot},
		}),
	}
	ps := &sidekickv1.Session{
		Id:   "agy:2",
		Tool: "agy",
		Conversation: &sidekickv1.Conversation{
			Id:       convID,
			Provider: "antigravity",
		},
		Activity: sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE,
	}
	act, actOk := state.ReadNativeActivity(stateDir, ps.Tool, convID, now)
	if !actOk || act.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("native PostInvocation act = (%+v, %v), want WORKING", act, actOk)
	}
	ps.Activity = act.Activity
	ps.StatusText = act.StatusText
	ps.ActivitySinceUnixMs = act.UpdatedMs
	svc.enrichActivityFromTranscript(context.Background(), ps, act, actOk, now)
	if ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE || ps.StatusText != "" {
		t.Fatalf("after final prose reply = (%v, %q), want IDLE / empty", ps.Activity, ps.StatusText)
	}
	if ps.LastReplyPreview != "已完成全部修改。" {
		t.Fatalf("LastReplyPreview = %q, want %q", ps.LastReplyPreview, "已完成全部修改。")
	}

	// A newer PreInvocation after the older prose reply must stay WORKING.
	laterISO := now.Add(10 * time.Second).Format(time.RFC3339)
	eventLine2 := `{"conversationId":"` + convID + `","hookEventName":"PreInvocation","timestamp":"` + laterISO + `"}` + "\n"
	if err := os.WriteFile(filepath.Join(eventsDir, "agy-unknown.jsonl"), []byte(eventLine+eventLine2), 0o600); err != nil {
		t.Fatal(err)
	}
	act2, actOk2 := state.ReadNativeActivity(stateDir, ps.Tool, convID, now.Add(12*time.Second))
	ps.Activity = act2.Activity
	ps.StatusText = act2.StatusText
	ps.ActivitySinceUnixMs = act2.UpdatedMs
	svc.enrichActivityFromTranscript(context.Background(), ps, act2, actOk2, now.Add(12*time.Second))
	if ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING {
		t.Fatalf("newer PreInvocation after old prose = (%v, %q), want WORKING", ps.Activity, ps.StatusText)
	}
}

type countingMockMux struct {
	*fakeMux
	listCalls int
}

func (c *countingMockMux) List(ctx context.Context) ([]mux.Session, error) {
	c.listCalls++
	return c.fakeMux.List(ctx)
}

func TestListSessionsCacheAndInvalidation(t *testing.T) {
	mm := &countingMockMux{
		fakeMux: &fakeMux{
			sessions: map[string]mux.Session{
				"codex_1": {ID: "codex_1", Tool: "codex", InstanceID: "1", Backend: sidekickv1.Backend_BACKEND_TMUX},
			},
		},
	}
	svc := &Service{
		StateDir: t.TempDir(),
		Tmux:     mm,
		ops:      newOpRegistry(),
	}
	for i := 0; i < 4; i++ {
		got, err := svc.ListSessions(context.Background())
		if err != nil || len(got) != 1 {
			t.Fatalf("ListSessions #%d failed: len=%d err=%v", i, len(got), err)
		}
	}
	if mm.listCalls != 1 {
		t.Fatalf("expected 500ms cache to coalesce 4 ListSessions into 1 mux scan, got %d", mm.listCalls)
	}
	svc.invalidateSessionsCache()
	_, _ = svc.ListSessions(context.Background())
	if mm.listCalls != 2 {
		t.Fatalf("expected invalidation to trigger fresh mux scan, got %d", mm.listCalls)
	}
}

type fakeRuntimePagedSess struct {
	id   string
	tool string
	cwd  string
	conv string
	msgs []*sidekickv1.Message
}

func (s *fakeRuntimePagedSess) ID() string                               { return s.id }
func (s *fakeRuntimePagedSess) Tool() string                             { return s.tool }
func (s *fakeRuntimePagedSess) Cwd() string                              { return s.cwd }
func (s *fakeRuntimePagedSess) Config() *sidekickv1.SessionConfig        { return nil }
func (s *fakeRuntimePagedSess) SendPrompt(context.Context, string) error { return nil }
func (s *fakeRuntimePagedSess) Compact(context.Context, string) error    { return nil }
func (s *fakeRuntimePagedSess) Interrupt(context.Context) error          { return nil }
func (s *fakeRuntimePagedSess) Close() error                             { return nil }
func (s *fakeRuntimePagedSess) PendingRequests() []*sidekickv1.RuntimeRequest {
	return nil
}
func (s *fakeRuntimePagedSess) SetConfig(context.Context, *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	return nil, nil
}
func (s *fakeRuntimePagedSess) RespondRequest(context.Context, *sidekickv1.RespondRuntimeRequest) error {
	return nil
}
func (s *fakeRuntimePagedSess) LatestUserSeq() uint64 { return 0 }
func (s *fakeRuntimePagedSess) SubscribeWindow(context.Context, uint64, uint32, bool) <-chan runtime.Event {
	ch := make(chan runtime.Event)
	close(ch)
	return ch
}
func (s *fakeRuntimePagedSess) ProtoSession() *sidekickv1.Session {
	return &sidekickv1.Session{
		Id:           s.id,
		Tool:         s.tool,
		Cwd:          s.cwd,
		Conversation: &sidekickv1.Conversation{Id: s.conv, Provider: s.tool, Resumable: true},
		Live:         true,
	}
}
func (s *fakeRuntimePagedSess) Messages(afterSeq uint64, limit uint32) []*sidekickv1.Message {
	msgs, _, _ := s.MessagesPage(afterSeq, 0, limit)
	return msgs
}
func (s *fakeRuntimePagedSess) MessagesPage(afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, uint64) {
	n := len(s.msgs)
	if n == 0 {
		return nil, false, 0
	}
	latest := s.msgs[n-1].Seq
	if limit == 0 || limit > 500 {
		limit = 500
	}
	if beforeSeq > 0 {
		end := n
		for end > 0 && s.msgs[end-1].Seq >= beforeSeq {
			end--
		}
		if end == 0 {
			return nil, false, latest
		}
		start := max(0, end-int(limit))
		return s.msgs[start:end], start > 0, latest
	}
	if afterSeq > 0 {
		start := 0
		for start < n && s.msgs[start].Seq <= afterSeq {
			start++
		}
		if start >= n {
			return nil, false, latest
		}
		end := min(n, start+int(limit))
		return s.msgs[start:end], end < n, latest
	}
	start := max(0, n-int(limit))
	return s.msgs[start:n], start > 0, latest
}

func TestGetMessagesPageAvoidsPiFalseResetAndTruncatedTail(t *testing.T) {
	// Disk transcript only has 3 compact messages (seq 1..3), while live pi RPC
	// memory splits tool steps into 12 messages (seq 1..12).
	piRoot := t.TempDir()
	ws := t.TempDir()
	convID := "pi-conv-1"
	jsonl := strings.Join([]string{
		`{"type":"session","id":"` + convID + `","cwd":"` + ws + `","timestamp":"2026-12-03T01:00:00Z"}`,
		`{"type":"message","id":"m1","parentId":"","timestamp":"2026-12-03T01:00:01Z","message":{"role":"user","content":"hi"}}`,
		`{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-03T01:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"working"},{"type":"toolCall","id":"c1","name":"bash","arguments":{}}]}}`,
		`{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-03T01:00:03Z","message":{"role":"toolResult","toolCallId":"c1","content":"ok"}}`,
	}, "\n") + "\n"
	sessFile := filepath.Join(piRoot, "sess.jsonl")
	if err := os.WriteFile(sessFile, []byte(jsonl), 0o600); err != nil {
		t.Fatal(err)
	}

	hist := history.NewRegistry(map[string]history.ToolCfg{"pi": {Root: piRoot}})
	rtMgr := runtime.NewManager(t.TempDir(), hist)
	var memMsgs []*sidekickv1.Message
	for i := uint64(1); i <= 12; i++ {
		memMsgs = append(memMsgs, &sidekickv1.Message{
			Seq:  i,
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "msg-" + strconv.FormatUint(i, 10)}},
			}},
		})
	}
	rtMgr.RegisterForTest(&fakeRuntimePagedSess{
		id:   "pi abc123",
		tool: "pi",
		cwd:  ws,
		conv: convID,
		msgs: memMsgs,
	})

	svc := &Service{
		StateDir: t.TempDir(),
		Cfg:      config.BridgeConfig{Tools: []string{"pi"}},
		History:  hist,
		Runtime:  rtMgr,
	}

	// Re-entering with cached max seq=12 must NOT fall back to disk (latest=3) or trigger reset.
	msgs, more, latestSeq, err := svc.GetMessagesPage(context.Background(), "pi", convID, 12, 0, 500)
	if err != nil {
		t.Fatalf("caught-up GetMessagesPage error = %v", err)
	}
	if len(msgs) != 0 || more || latestSeq != 12 {
		t.Fatalf("caught-up page = (len=%d, more=%v, latest=%d), want 0/false/12", len(msgs), more, latestSeq)
	}

	// Initial tail fetch with limit=5 must return newest 8..12 with hasMore=true, NOT oldest 1..5.
	msgs, more, latestSeq, err = svc.GetMessagesPage(context.Background(), "pi", convID, 0, 0, 5)
	if err != nil {
		t.Fatalf("tail GetMessagesPage error = %v", err)
	}
	if !more || latestSeq != 12 || len(msgs) != 5 || msgs[0].Seq != 8 || msgs[4].Seq != 12 {
		t.Fatalf("tail page = (len=%d, first=%d, last=%d, more=%v, latest=%d), want 8..12 more=true latest=12",
			len(msgs), msgs[0].Seq, msgs[len(msgs)-1].Seq, more, latestSeq)
	}

	// Scrolling up (beforeSeq=8) must stay inside runtime session seq space.
	msgs, more, latestSeq, err = svc.GetMessagesPage(context.Background(), "pi", convID, 0, 8, 4)
	if err != nil {
		t.Fatalf("beforeSeq GetMessagesPage error = %v", err)
	}
	if !more || latestSeq != 12 || len(msgs) != 4 || msgs[0].Seq != 4 || msgs[3].Seq != 7 {
		t.Fatalf("beforeSeq page = (len=%d, first=%d, last=%d, more=%v, latest=%d), want 4..7 more=true latest=12",
			len(msgs), msgs[0].Seq, msgs[len(msgs)-1].Seq, more, latestSeq)
	}
}
