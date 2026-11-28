package runtime

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Helper subprocess entrypoint executed when GO_WANT_HELPER_PROCESS=1.
func TestHelperAgentProcess(_ *testing.T) {
	if os.Getenv("GO_WANT_HELPER_PROCESS") != "1" {
		return
	}
	script := os.Getenv("SIDEKICK_TEST_AGENT")
	if script == "" {
		os.Exit(2)
	}
	cmd := exec.Command("python3", "-u", "-c", script)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		os.Exit(1)
	}
	os.Exit(0)
}

func makeFakeCmdFactory(scripts map[string]string) CommandFactory {
	exe, _ := os.Executable()
	return func(ctx context.Context, tool, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		script, ok := scripts[tool]
		if !ok {
			return nil, fmt.Errorf("unexpected tool %s", tool)
		}
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(),
			"GO_WANT_HELPER_PROCESS=1",
			"SIDEKICK_TEST_AGENT="+script,
		)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	}
}

func waitRuntimeEvent(t *testing.T, ch <-chan Event, timeout time.Duration, pred func(Event) bool) Event {
	t.Helper()
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	for {
		select {
		case ev, ok := <-ch:
			if !ok {
				t.Fatal("runtime event channel closed before expected event")
			}
			if pred(ev) {
				return ev
			}
		case <-timer.C:
			t.Fatal("timed out waiting for runtime event")
		}
	}
}

func TestPiRPCLifecycleConfigApprovalsAndUserInput(t *testing.T) {
	piScript := `
import json, sys, time
cur_model = {"id": "deepseek/deepseek-v4.1-flash", "name": "DeepSeek V4.1", "provider": "commandcode", "reasoning": True}
cur_thinking = "high"
print(json.dumps({"type":"extension_ui_request","id":"boot-1","method":"setStatus","statusKey":"init"}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off","low","medium","high","xhigh"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[cur_model, {"id":"gpt-5.6-luna","name":"GPT-5.6 Luna","provider":"openai-codex","reasoning":True,"thinkingLevelMap":{"xhigh":"xhigh"}}]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"model":cur_model,"thinkingLevel":cur_thinking,"isStreaming":False,"sessionId":"pi-conv-rpc-1"}}), flush=True)
    elif t == "set_model":
        cur_model = {"id": msg["modelId"], "name": msg["modelId"], "provider": msg["provider"], "reasoning": True}
        cur_thinking = "medium"
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":cur_model}), flush=True)
    elif t == "set_thinking_level":
        cur_thinking = msg["level"]
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{}}), flush=True)
    elif t == "prompt":
        txt = msg.get("message", "")
        if txt.startswith("/sidekick-mode"):
            continue
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"message_start","message":{"role":"assistant","model":cur_model["id"]}}), flush=True)
        print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"Plan edit"}}), flush=True)
        print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"toolcall_start","id":"tc1","toolName":"bash"}}), flush=True)
        print(json.dumps({"type":"extension_ui_request","id":"ui-confirm-1","method":"confirm","title":"允许执行 bash？","message":"go test ./..."}), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == "ui-confirm-1" and resp["confirmed"] is True
        print(json.dumps({"type":"tool_execution_start","toolCallId":"tc1","toolName":"bash","args":{"command":"go test ./..."}}), flush=True)
        time.sleep(0.12)
        print(json.dumps({"type":"tool_execution_update","toolCallId":"tc1","toolName":"bash","partialResult":{"content":[{"type":"text","text":"running chunk 1\n"}]}}), flush=True)
        print(json.dumps({"type":"tool_execution_end","toolCallId":"tc1","toolName":"bash","result":{"content":[{"type":"text","text":"running chunk 1\nPASS"}]},"isError":False}), flush=True)
        print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"完成："+cur_thinking}}), flush=True)
        print(json.dumps({"type":"message_end","message":{"id":"m2","role":"assistant","model":cur_model["id"],"stopReason":"toolUse","content":[{"type":"thinking","thinking":"Plan edit"},{"type":"toolCall","id":"tc1","name":"bash","arguments":{"command":"go test ./..."}}]}}), flush=True)
        print(json.dumps({"type":"message_end","message":{"id":"m3","role":"assistant","model":cur_model["id"],"stopReason":"stop","content":[{"type":"text","text":"完成："+cur_thinking}]}}), flush=True)
        print(json.dumps({"type":"agent_settled"}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)

	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"pi": piScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	sess, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	cfg := sess.Config()
	if cfg == nil || len(cfg.AvailableModels) != 2 || cfg.ThinkingLevel != "high" {
		t.Fatalf("unexpected initial Pi config: %+v", cfg)
	}

	// Switch model + thinking while idle (mid-typing without sending input).
	cfg, err = sess.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId:     sess.ID(),
		Model:         "openai-codex/gpt-5.6-luna",
		ThinkingLevel: "xhigh",
		RuntimeMode:   sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS,
	})
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Model != "openai-codex/gpt-5.6-luna" || cfg.ThinkingLevel != "xhigh" {
		t.Fatalf("expected updated Pi config, got %+v", cfg)
	}

	subCtx, subCancel := context.WithCancel(ctx)
	defer subCancel()
	ch := sess.Subscribe(subCtx, 0)

	if err := sess.SendPrompt(ctx, "跑一次测试"); err != nil {
		t.Fatal(err)
	}

	// Wait for approval request from Pi extension_ui_request confirm.
	reqEv := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Request != nil && !e.Request.Resolved && e.Request.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL
	})
	if err := sess.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{
		SessionId: sess.ID(),
		RequestId: reqEv.Request.RequestId,
		Decision:  "acceptForSession",
	}); err != nil {
		t.Fatal(err)
	}

	// Verify Pi live RUNNING toolcall -> streaming partialResult -> COMPLETED in-place seq update.
	var callSeq uint64
	evStart := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && len(e.Message.Parts) > 0 && e.Message.Parts[0].GetToolCall() != nil &&
			e.Message.Parts[0].GetToolCall().Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
	})
	callSeq = evStart.Message.Seq

	evPartial := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_TOOL &&
			e.Message.Parts[0].GetToolResult().GetOutput() == "running chunk 1\n"
	})
	resSeq := evPartial.Message.Seq

	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Seq == callSeq &&
			e.Message.Parts[0].GetToolCall().GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
	})
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Seq == resSeq &&
			e.Message.Parts[0].GetToolResult().GetOutput() == "running chunk 1\nPASS"
	})

	// Live thinking + text draft + committed final message mentioning cur_thinking == xhigh.
	finalEv := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "m3"
	})
	if got := finalEv.Message.Parts[0].GetText().GetText(); got != "完成：xhigh" {
		t.Fatalf("expected xhigh completion text, got %q", got)
	}
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
}

func TestCodexClaudeAndACPDrivers(t *testing.T) {
	codexScript := `
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"id":msg["id"],"result":{"userAgent":"codex-test"}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"id":msg["id"],"result":{"data":[{"id":"gpt-5.4","model":"gpt-5.4","displayName":"GPT-5.4","isDefault":True,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"medium"},{"reasoningEffort":"high"}]}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"id":msg["id"],"result":{"thread":{"id":"codex-thr-1"},"model":"gpt-6.1-terra","reasoningEffort":"high","approvalPolicy":"never"}}), flush=True)
    elif m == "turn/start":
        assert msg["params"].get("summary") == "detailed"
        print(json.dumps({"id":msg["id"],"result":{"turn":{"id":"turn-1"}}}), flush=True)
        print(json.dumps({"method":"turn/started","params":{"turn":{"id":"turn-1"}}}), flush=True)
        print(json.dumps({"method":"item/reasoning/summaryTextDelta","params":{"delta":"Check tests"}}), flush=True)
        print(json.dumps({"method":"item/started","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"go test ./...","cwd":"/tmp"}}}), flush=True)
        print(json.dumps({"id":9001,"method":"item/commandExecution/requestApproval","params":{"command":"go test ./..."}}), flush=True)
        ans = json.loads(sys.stdin.readline())
        assert ans["id"] == 9001 and ans["result"]["decision"] == "accept"
        time.sleep(0.12)
        print(json.dumps({"method":"item/commandExecution/outputDelta","params":{"itemId":"cmd-1","delta":"ok chunk\n"}}), flush=True)
        print(json.dumps({"method":"item/completed","params":{"item":{"id":"cmd-1","type":"commandExecution","command":"go test ./...","cwd":"/tmp","status":"completed","aggregatedOutput":"ok chunk\nPASS","exitCode":0}}}), flush=True)
        print(json.dumps({"method":"item/agentMessage/delta","params":{"delta":"Codex done"}}), flush=True)
        print(json.dumps({"method":"item/completed","params":{"item":{"id":"msg-1","type":"agentMessage","text":"Codex done"}}}), flush=True)
        print(json.dumps({"method":"turn/completed","params":{"turn":{"id":"turn-1","status":"completed"}}}), flush=True)
`
	claudeScript := `
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "control_request":
        sub = msg["request"]["subtype"]
        rid = msg["request_id"]
        if sub == "initialize":
            print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":rid,"response":{"models":[{"value":"claude-sonnet-4-5","displayName":"Sonnet 4.5"}]}}}), flush=True)
        else:
            print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":rid,"response":{}}}), flush=True)
    elif t == "user":
        print(json.dumps({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu-1","name":"Bash"}}}), flush=True)
        print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Claude working"}}}), flush=True)
        print(json.dumps({"type":"control_request","request_id":"ask-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"header":"方向","question":"选哪个？","options":[{"label":"A"},{"label":"B"}]}]}}}), flush=True)
        ans = json.loads(sys.stdin.readline())
        assert ans["response"]["response"]["updatedInput"]["answers"]["选哪个？"] == "A"
        print(json.dumps({"type":"assistant","uuid":"cl-a1","message":{"role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"已选 A。"}]}}), flush=True)
        print(json.dumps({"type":"result","subtype":"success"}), flush=True)
`
	acpScript := `
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-s1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"},{"modelId":"gemini-3-flash","name":"Gemini 3 Flash"}]},"configOptions":[{"id":"thought","category":"thought_level","currentValue":"medium","options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}]}}), flush=True)
    elif m == "session/set_config_option":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"Thinking ACP"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"acp-tc-1","title":"Run ls","kind":"command","rawInput":{"cmd":"ls"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"toolCall":{"title":"Run ls","kind":"command","rawInput":{"cmd":"ls"}},"options":[{"optionId":"allow-1","name":"Allow","kind":"allow_once"},{"optionId":"deny-1","name":"Deny","kind":"reject_once"}]}}), flush=True)
        ans = json.loads(sys.stdin.readline())
        assert ans["id"] == 77 and ans["result"]["outcome"]["optionId"] == "allow-1"
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"acp-tc-1","status":"completed","rawOutput":"fileA"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"ACP reply"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"stopReason":"end_turn"}}), flush=True)
`

	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{
		"codex":       codexScript,
		"claude":      claudeScript,
		"antigravity": acpScript,
		"devin":       acpScript,
	}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()

	// 1. Codex: thread/start config takes precedence and live commandExecution streams RUNNING -> outputDelta -> COMPLETED.
	cs, err := mgr.Start(ctx, "codex", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	if cs.Config().Model != "gpt-6.1-terra" || cs.Config().ThinkingLevel != "high" || cs.Config().RuntimeMode != sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS || len(cs.Config().AvailableModels) != 2 {
		t.Fatalf("unexpected codex config: %+v", cs.Config())
	}
	_, _ = cs.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId:     cs.ID(),
		ThinkingLevel: "high",
		RuntimeMode:   sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED,
	})
	cCh := cs.Subscribe(ctx, 0)
	if err := cs.SendPrompt(ctx, "run tests"); err != nil {
		t.Fatal(err)
	}
	cCmdStart := waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && len(e.Message.Parts) > 0 && e.Message.Parts[0].GetToolCall() != nil &&
			e.Message.Parts[0].GetToolCall().Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
	})
	cReq := waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool { return e.Request != nil && !e.Request.Resolved })
	_ = cs.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{SessionId: cs.ID(), RequestId: cReq.Request.RequestId, Decision: "accept"})
	cLiveOut := waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_TOOL &&
			e.Message.Parts[0].GetToolResult().GetOutput() == "ok chunk\n"
	})
	waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Seq == cCmdStart.Message.Seq &&
			e.Message.Parts[0].GetToolCall().GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
	})
	waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Seq == cLiveOut.Message.Seq &&
			e.Message.Parts[0].GetToolResult().GetOutput() == "ok chunk\nPASS"
	})
	waitRuntimeEvent(t, cCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "msg-1"
	})

	// 2. Claude
	ls, err := mgr.Start(ctx, "claude", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	_, _ = ls.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{SessionId: ls.ID(), ThinkingLevel: "max"})
	lCh := ls.Subscribe(ctx, 0)
	_ = ls.SendPrompt(ctx, "ask me")
	waitRuntimeEvent(t, lCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && len(e.Message.Parts) > 0 && e.Message.Parts[0].GetToolCall() != nil &&
			e.Message.Parts[0].GetToolCall().Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
	})
	lReq := waitRuntimeEvent(t, lCh, 4*time.Second, func(e Event) bool {
		return e.Request != nil && !e.Request.Resolved && e.Request.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT
	})
	_ = ls.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{
		SessionId: ls.ID(),
		RequestId: lReq.Request.RequestId,
		Answers:   []*sidekickv1.RuntimeAnswer{{QuestionId: "选哪个？", SelectedValues: []string{"A"}}},
	})
	waitRuntimeEvent(t, lCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Id == "cl-a1"
	})

	// 3. Antigravity & Devin via ACP
	for _, tool := range []string{"agy", "devin"} {
		as, err := mgr.Start(ctx, tool, ws, "", "")
		if err != nil {
			t.Fatalf("%s start: %v", tool, err)
		}
		if as.Config().Model != "gemini-3-pro" || len(as.Config().AvailableThinkingLevels) != 3 {
			t.Fatalf("%s unexpected config: %+v", tool, as.Config())
		}
		_, _ = as.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{SessionId: as.ID(), ThinkingLevel: "high"})
		aCh := as.Subscribe(ctx, 0)
		_ = as.SendPrompt(ctx, "check")
		aToolStart := waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool {
			return e.Message != nil && len(e.Message.Parts) > 0 && e.Message.Parts[0].GetToolCall() != nil &&
				e.Message.Parts[0].GetToolCall().Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
		})
		aReq := waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool { return e.Request != nil && !e.Request.Resolved })
		_ = as.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{SessionId: as.ID(), RequestId: aReq.Request.RequestId, Decision: "accept"})
		waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool {
			return e.Message != nil && e.Message.Seq == aToolStart.Message.Seq &&
				e.Message.Parts[0].GetToolCall().GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
		})
		waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool {
			if e.Message == nil || e.Message.Role != sidekickv1.Role_ROLE_ASSISTANT {
				return false
			}
			for _, p := range e.Message.Parts {
				if p.GetText() != nil && p.GetText().GetText() == "ACP reply" {
					return true
				}
			}
			return false
		})
	}
}
