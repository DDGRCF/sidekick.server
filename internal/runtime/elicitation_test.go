package runtime

import (
	"bytes"
	"context"
	"encoding/json"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type formSink struct{ bytes.Buffer }

func (*formSink) Close() error { return nil }

func TestFormRequestsAcrossDrivers(t *testing.T) {
	for _, tool := range []string{"codex", "opencode", "devin", "grok", "antigravity"} {
		t.Run(tool, func(t *testing.T) {
			b := newSessionBase(StartSpec{Tool: tool, SID: "test", Cwd: t.TempDir()}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED)
			w := &formSink{}
			proc := &stdioProc{stdin: w}
			msg := jsonRPCResponse{ID: json.RawMessage("42"), Params: json.RawMessage(`{"mode":"form","message":"choose","requestedSchema":{"type":"object","required":["choice"],"properties":{"choice":{"type":"string","oneOf":[{"const":"abc","title":"ABC"}]},"flags":{"type":"array","items":{"anyOf":[{"const":"x","title":"X"},{"const":"y","title":"Y"}]}},"count":{"type":"integer"},"ok":{"type":"boolean"}}}}`)}
			var reply func(context.Context, *sidekickv1.RespondRuntimeRequest) error
			if tool == "codex" {
				s := &codexRPCSession{sessionBase: b, proc: proc, srvReqs: map[string]codexServerReq{}}
				msg.Method = "mcpServer/elicitation/request"
				s.handleServerRequest(msg)
				reply = s.RespondRequest
			} else {
				s := &acpRPCSession{sessionBase: b, proc: proc, srvReqs: map[string]acpServerReq{}}
				msg.Method = "elicitation/create"
				s.handleServerRequest(msg)
				reply = s.RespondRequest
			}
			reqs := b.PendingRequests()
			if len(reqs) != 1 || len(reqs[0].Questions) != 4 {
				t.Fatal(reqs)
			}
			q := reqs[0].Questions
			if q[0].Options[0].Label != "ABC" || !q[2].MultiSelect || q[3].Options[0].Id != "true" {
				t.Fatal(q)
			}
			r := &sidekickv1.RespondRuntimeRequest{RequestId: reqs[0].RequestId}
			if reply(context.Background(), r) == nil || len(b.PendingRequests()) != 1 {
				t.Fatal("missing required field should allow retry")
			}
			r.Answers = []*sidekickv1.RuntimeAnswer{
				{QuestionId: "choice", SelectedValues: []string{"abc"}},
				{QuestionId: "flags", SelectedValues: []string{"x", "y"}},
				{QuestionId: "count", CustomText: "5"},
				{QuestionId: "ok", SelectedValues: []string{"false"}},
			}
			if err := reply(context.Background(), r); err != nil {
				t.Fatal(err)
			}
			var got struct {
				Result struct {
					Content json.RawMessage
					Action  string
				}
			}
			if json.Unmarshal(w.Bytes(), &got) != nil || got.Result.Action != "accept" || string(got.Result.Content) != `{"choice":"abc","count":5,"flags":["x","y"],"ok":false}` {
				t.Fatal(w.String())
			}
		})
	}
}

func TestCodexPermissionAndWithdrawal(t *testing.T) {
	w := &formSink{}
	s := &codexRPCSession{sessionBase: newSessionBase(StartSpec{Tool: "codex", SID: "test", Cwd: t.TempDir()}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED), proc: &stdioProc{stdin: w}, srvReqs: map[string]codexServerReq{}}
	s.markToolApprovedForSession("command")
	msg := jsonRPCResponse{ID: json.RawMessage("1"), Method: "item/permissions/requestApproval", Params: json.RawMessage(`{"permissions":{"network":{"enabled":true}}}`)}
	s.handleServerRequest(msg)
	r := s.PendingRequests()
	if len(r) != 1 || len(r[0].ApprovalOptions) != 2 {
		t.Fatal(r)
	}
	if err := s.RespondRequest(context.Background(), &sidekickv1.RespondRuntimeRequest{RequestId: r[0].RequestId, Decision: "accept"}); err != nil {
		t.Fatal(err)
	}
	if !bytes.Contains(w.Bytes(), []byte(`"permissions":{"network":{"enabled":true}},"scope":"turn"`)) {
		t.Fatal(w.String())
	}
	msg.ID = json.RawMessage("2")
	s.handleServerRequest(msg)
	s.handleNotification("serverRequest/resolved", json.RawMessage(`{"requestId":2}`))
	if len(s.PendingRequests()) != 0 || len(s.srvReqs) != 0 {
		t.Fatal("withdrawn permission still active")
	}
	w.Reset()
	msg.Method = "other/request"
	s.handleServerRequest(msg)
	if !bytes.Contains(w.Bytes(), []byte(`"code":-32601`)) {
		t.Fatal(w.String())
	}
}
