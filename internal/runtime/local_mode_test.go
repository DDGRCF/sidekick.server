package runtime

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestResolveLocalDefaultRuntimeMode(t *testing.T) {
	home := t.TempDir()
	cwd := filepath.Join(home, "repo")
	if err := os.MkdirAll(cwd, 0o755); err != nil {
		t.Fatal(err)
	}

	// Pi defaults to full-access to match native local interactive execution.
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		t.Fatalf("pi default = %v, want FULL_ACCESS", got)
	}
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "approval-required", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED {
		t.Fatalf("pi global override = %v, want APPROVAL_REQUIRED", got)
	}
	if got := resolveLocalDefaultRuntimeMode("pi", cwd, "full-access", map[string]string{"pi": "auto-accept-edits"}, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS {
		t.Fatalf("pi per-tool override = %v, want AUTO_ACCEPT_EDITS", got)
	}

	// Codex reads ~/.codex/config.toml approval_policy.
	codexDir := filepath.Join(home, ".codex")
	if err := os.MkdirAll(codexDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for pol, want := range map[string]sidekickv1.RuntimeMode{
		"never":      sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS,
		"on-request": sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO,
		"untrusted":  sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED,
	} {
		if err := os.WriteFile(filepath.Join(codexDir, "config.toml"), []byte("approval_policy = \""+pol+"\"\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := resolveLocalDefaultRuntimeMode("codex", cwd, "", nil, home); got != want {
			t.Fatalf("codex approval_policy=%q -> %v, want %v", pol, got, want)
		}
	}

	// Claude precedence: cwd/.claude/settings.local.json > cwd/.claude/settings.json > home/.claude/settings.json.
	if err := os.MkdirAll(filepath.Join(home, ".claude"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(cwd, ".claude"), 0o755); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(filepath.Join(home, ".claude", "settings.json"), []byte(`{"permissions":{"defaultMode":"default"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED {
		t.Fatalf("claude home setting = %v, want APPROVAL_REQUIRED", got)
	}
	_ = os.WriteFile(filepath.Join(cwd, ".claude", "settings.json"), []byte(`{"permissions":{"defaultMode":"acceptEdits"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS {
		t.Fatalf("claude project setting = %v, want AUTO_ACCEPT_EDITS", got)
	}
	_ = os.WriteFile(filepath.Join(cwd, ".claude", "settings.local.json"), []byte(`{"permissions":{"defaultMode":"bypassPermissions"}}`), 0o600)
	if got := resolveLocalDefaultRuntimeMode("claude", cwd, "", nil, home); got != sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS {
		t.Fatalf("claude project local setting = %v, want FULL_ACCESS", got)
	}
}

type nopWriteCloser struct {
	bytes.Buffer
}

func (nopWriteCloser) Close() error { return nil }

func TestACPAutoApprovesPermissionUnderFullAccess(t *testing.T) {
	var out nopWriteCloser
	proc := &stdioProc{stdin: &out}
	spec := StartSpec{
		SID:  "antigravity 1234",
		Tool: "antigravity",
		Cwd:  "/repo",
	}
	sess := &acpRPCSession{
		sessionBase: newSessionBase(spec, sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS),
		proc:        proc,
		pending:     make(map[string]*acpPendingCall),
		srvReqs:     make(map[string]acpServerReq),
	}
	params := json.RawMessage(`{"toolCall":{"title":"Run pwd","kind":"command","rawInput":{"cmd":"pwd"}},"options":[{"optionId":"allow-1","name":"Allow","kind":"allow_once"}]}`)
	sess.handleServerRequest(jsonRPCResponse{
		ID:     json.RawMessage(`42`),
		Method: "session/request_permission",
		Params: params,
	})
	if len(sess.PendingRequests()) != 0 {
		t.Fatalf("expected 0 pending requests under FULL_ACCESS, got %d", len(sess.PendingRequests()))
	}
	if !bytes.Contains(out.Bytes(), []byte(`"optionId":"allow-1"`)) {
		t.Fatalf("expected auto-approve write to stdin, got %q", out.String())
	}
}

func TestACPAcceptForSessionCachesAndAutoApprovesQueuedAndFutureRequests(t *testing.T) {
	var out nopWriteCloser
	proc := &stdioProc{stdin: &out}
	spec := StartSpec{
		SID:  "antigravity 5678",
		Tool: "antigravity",
		Cwd:  "/repo",
	}
	sess := &acpRPCSession{
		sessionBase: newSessionBase(spec, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED),
		proc:        proc,
		pending:     make(map[string]*acpPendingCall),
		srvReqs:     make(map[string]acpServerReq),
	}

	// Two concurrent command permission requests arrive before the user taps "本会话允许".
	p1 := json.RawMessage(`{"toolCall":{"title":"Run git status","kind":"command","rawInput":{"cmd":"git status"}},"options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"},{"optionId":"allow-sess","name":"Allow session","kind":"allow_session"}]}`)
	p2 := json.RawMessage(`{"toolCall":{"title":"Run go test","kind":"command","rawInput":{"cmd":"go test"}},"options":[{"optionId":"allow-once-2","name":"Allow once","kind":"allow_once"}]}`)
	sess.handleServerRequest(jsonRPCResponse{ID: json.RawMessage(`101`), Method: "session/request_permission", Params: p1})
	sess.handleServerRequest(jsonRPCResponse{ID: json.RawMessage(`102`), Method: "session/request_permission", Params: p2})

	pending := sess.PendingRequests()
	if len(pending) != 2 {
		t.Fatalf("expected 2 pending requests, got %d", len(pending))
	}

	// Approve the first with acceptForSession: must resolve #101 with allow-sess AND auto-approve queued #102.
	if err := sess.RespondRequest(context.Background(), &sidekickv1.RespondRuntimeRequest{
		RequestId: pending[0].RequestId,
		Decision:  "acceptForSession",
	}); err != nil {
		t.Fatalf("RespondRequest failed: %v", err)
	}
	if len(sess.PendingRequests()) != 0 {
		t.Fatalf("expected queued same-tool request to be auto-approved, remaining=%d", len(sess.PendingRequests()))
	}
	written := out.String()
	if !bytes.Contains([]byte(written), []byte(`"optionId":"allow-sess"`)) || !bytes.Contains([]byte(written), []byte(`"optionId":"allow-once-2"`)) {
		t.Fatalf("expected both #101 and queued #102 to be written to stdin, got %q", written)
	}

	// Subsequent same-tool permission request must auto-approve without prompting again.
	p3 := json.RawMessage(`{"toolCall":{"title":"Run ls","kind":"command","rawInput":{"cmd":"ls"}},"options":[{"optionId":"allow-once-3","name":"Allow once","kind":"allow_once"}]}`)
	sess.handleServerRequest(jsonRPCResponse{ID: json.RawMessage(`103`), Method: "session/request_permission", Params: p3})
	if len(sess.PendingRequests()) != 0 {
		t.Fatalf("expected future same-tool request to auto-approve, got %d pending", len(sess.PendingRequests()))
	}
	if !bytes.Contains(out.Bytes(), []byte(`"optionId":"allow-once-3"`)) {
		t.Fatalf("expected #103 auto-approve write to stdin, got %q", out.String())
	}
}

func TestMessageReplyPreviewAndSetRunningUpdatedOrder(t *testing.T) {
	userMsg := &sidekickv1.Message{
		Role:  sidekickv1.Role_ROLE_USER,
		Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "ignored user prompt"}}}},
	}
	if got := MessageReplyPreview(userMsg, 180); got != "" {
		t.Fatalf("user message preview = %q, want empty", got)
	}

	raw := "### 总结\n- 已修复 **审批** 逻辑，详见 [docs](https://example.com) 中的 `RespondRequest`。\n```go\nreturn nil\n```"
	assistantMsg := &sidekickv1.Message{
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: raw}}}},
	}
	got := MessageReplyPreview(assistantMsg, 180)
	want := "总结 已修复 审批 逻辑，详见 docs 中的 RespondRequest。 return nil"
	if got != want {
		t.Fatalf("MessageReplyPreview = %q, want %q", got, want)
	}
	if truncated := MessageReplyPreview(assistantMsg, 8); truncated != "总结 已修复 …" && []rune(truncated)[len([]rune(truncated))-1] != '…' {
		t.Fatalf("truncated preview = %q, want ellipsis suffix within 8 runes", truncated)
	}

	b := newSessionBase(StartSpec{
		SID:  "codex 1234",
		Tool: "codex",
		Cwd:  "/repo",
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED)
	b.setRunning(true)
	b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "m1", "gpt-5", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "**全部单测已通过**"}},
	})

	ch := b.SubscribeWindow(t.Context(), ^uint64(0), 0, false)
	// Drain initial snapshot (Config running=true).
	<-ch
	b.setRunning(false)
	ev1 := <-ch
	ev2 := <-ch
	if ev1.Updated == nil || ev1.Updated.LastReplyPreview != "全部单测已通过" || ev1.Updated.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("first event on setRunning(false) = %+v, want Updated IDLE with preview", ev1)
	}
	if ev2.Config == nil || ev2.Config.IsRunning {
		t.Fatalf("second event on setRunning(false) = %+v, want Config IsRunning=false", ev2)
	}
}

func TestSessionBaseMessagesPageWindowAndPagination(t *testing.T) {
	b := newSessionBase(StartSpec{
		SID:  "pi 9999",
		Tool: "pi",
		Cwd:  "/repo",
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS)
	for i := 1; i <= 10; i++ {
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: string(rune('a' + i - 1))}},
		})
	}

	// Tail window: newest 4 (7..10), hasMore=true, latestSeq=10.
	msgs, more, latest := b.MessagesPage(0, 0, 4)
	if latest != 10 || !more || len(msgs) != 4 || msgs[0].Seq != 7 || msgs[3].Seq != 10 {
		t.Fatalf("tail page = (len=%d, first=%d, last=%d, more=%v, latest=%d), want 7..10 more=true latest=10",
			len(msgs), msgs[0].Seq, msgs[len(msgs)-1].Seq, more, latest)
	}

	// Caught up: afterSeq=10 must return empty msgs AND true latestSeq=10 (no reset trigger).
	msgs, more, latest = b.MessagesPage(10, 0, 500)
	if len(msgs) != 0 || more || latest != 10 {
		t.Fatalf("caught-up page = (len=%d, more=%v, latest=%d), want 0/false/10", len(msgs), more, latest)
	}

	// Incremental with limit: afterSeq=6, limit=2 -> 7..8 with hasMore=true.
	msgs, more, latest = b.MessagesPage(6, 0, 2)
	if latest != 10 || !more || len(msgs) != 2 || msgs[0].Seq != 7 || msgs[1].Seq != 8 {
		t.Fatalf("afterSeq page = (len=%d, more=%v, latest=%d), want 7..8 more=true latest=10", len(msgs), more, latest)
	}

	// Backward pagination: beforeSeq=7, limit=3 -> 4..6 with hasMore=true.
	msgs, more, latest = b.MessagesPage(0, 7, 3)
	if latest != 10 || !more || len(msgs) != 3 || msgs[0].Seq != 4 || msgs[2].Seq != 6 {
		t.Fatalf("beforeSeq page = (len=%d, more=%v, latest=%d), want 4..6 more=true latest=10", len(msgs), more, latest)
	}

	// First page boundary: beforeSeq=4, limit=5 -> 1..3 with hasMore=false.
	msgs, more, latest = b.MessagesPage(0, 4, 5)
	if latest != 10 || more || len(msgs) != 3 || msgs[0].Seq != 1 || msgs[2].Seq != 3 {
		t.Fatalf("head page = (len=%d, more=%v, latest=%d), want 1..3 more=false latest=10", len(msgs), more, latest)
	}
}

func TestACPRejectsUnadvertisedDecisionsWithoutLosingRequest(t *testing.T) {
	var out nopWriteCloser
	sess := &acpRPCSession{sessionBase: newSessionBase(StartSpec{SID: "test", Tool: "opencode", Cwd: "/repo"}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED), proc: &stdioProc{stdin: &out}, srvReqs: make(map[string]acpServerReq)}
	sess.handleServerRequest(jsonRPCResponse{ID: json.RawMessage("101"), Method: "session/request_permission", Params: json.RawMessage(`{"options":[{"kind":"unknown","optionId":"unexpected"},{"kind":"allow_once","optionId":"once"}]}`)})
	r := sess.PendingRequests()[0]
	if len(r.ApprovalOptions) != 2 || r.ApprovalOptions[0].Id != "accept" || r.ApprovalOptions[1].Id != "decline" {
		t.Fatal(r)
	}
	for _, decision := range []string{"", "acceptForSession", "allow", "unknown"} {
		if err := sess.RespondRequest(context.Background(), &sidekickv1.RespondRuntimeRequest{RequestId: r.RequestId, Decision: decision}); err == nil || out.Len() != 0 || len(sess.PendingRequests()) != 1 {
			t.Fatalf("invalid decision %q consumed request", decision)
		}
	}
	if err := sess.RespondRequest(context.Background(), &sidekickv1.RespondRuntimeRequest{RequestId: r.RequestId, Decision: "decline"}); err != nil || !bytes.Contains(out.Bytes(), []byte("cancelled")) {
		t.Fatal(err, out.String())
	}
}

func TestACPAlwaysNeedsExplicitDecision(t *testing.T) {
	var out nopWriteCloser
	sess := &acpRPCSession{sessionBase: newSessionBase(StartSpec{SID: "test", Tool: "opencode", Cwd: "/repo"}, sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS), proc: &stdioProc{stdin: &out}, srvReqs: make(map[string]acpServerReq)}
	sess.handleServerRequest(jsonRPCResponse{ID: json.RawMessage("102"), Method: "session/request_permission", Params: json.RawMessage(`{"options":[{"kind":"allow_always","optionId":"permanent"}]}`)})
	pending := sess.PendingRequests()
	if len(pending) != 1 || out.Len() != 0 || pending[0].ApprovalOptions[0].Id != "acceptAlways" {
		t.Fatalf("unexpected persistent grant: %v %s", pending, out.String())
	}
	r := &sidekickv1.RespondRuntimeRequest{RequestId: pending[0].RequestId, Decision: "acceptForSession"}
	if err := sess.RespondRequest(context.Background(), r); err == nil || out.Len() != 0 {
		t.Fatal("session grant became permanent")
	}
	r.Decision = "acceptAlways"
	if err := sess.RespondRequest(context.Background(), r); err != nil || !bytes.Contains(out.Bytes(), []byte("permanent")) {
		t.Fatal(err, out.String())
	}
}
