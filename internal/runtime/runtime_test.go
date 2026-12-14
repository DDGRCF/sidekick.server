package runtime

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/history"
	_ "modernc.org/sqlite"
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

func waitForRuntimeFile(t *testing.T, path string, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for {
		if _, err := os.Stat(path); err == nil {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s", path)
		}
		time.Sleep(10 * time.Millisecond)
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
        levels = ["off","low","medium","high"] + (["xhigh"] if "gpt-5.6-luna" in cur_model["id"] else [])
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":levels}}), flush=True)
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
	containsLevel := func(levels []string, want string) bool {
		for _, lvl := range levels {
			if lvl == want {
				return true
			}
		}
		return false
	}
	if containsLevel(cfg.AvailableThinkingLevels, "xhigh") {
		t.Fatalf("initial high-only Pi model leaked xhigh: %+v", cfg.AvailableThinkingLevels)
	}
	var luna *sidekickv1.ModelOption
	for _, opt := range cfg.AvailableModels {
		if opt.Id == "openai-codex/gpt-5.6-luna" {
			luna = opt
		}
	}
	if luna == nil || !containsLevel(luna.ThinkingLevels, "xhigh") {
		t.Fatalf("xhigh-capable Pi model did not advertise xhigh: %+v", luna)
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
	ch := sess.SubscribeWindow(subCtx, 0, 0, false)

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
	cCh := cs.SubscribeWindow(ctx, 0, 0, false)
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
	lCh := ls.SubscribeWindow(ctx, 0, 0, false)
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
		aCh := as.SubscribeWindow(ctx, 0, 0, false)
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

func TestPiModelLevelsDoNotLeakXHighAndClampThinkingLevel(t *testing.T) {
	activeXHigh := []string{"off", "minimal", "low", "medium", "high", "xhigh"}
	xhighValue := "xhigh"
	highOnlyModel := piModelRecord{
		ID:        "deepseek-v4",
		Provider:  "commandcode",
		Reasoning: true,
	}
	xhighModel := piModelRecord{
		ID:               "gpt-5.6-luna",
		Provider:         "openai-codex",
		Reasoning:        true,
		ThinkingLevelMap: map[string]*string{"xhigh": &xhighValue},
	}
	hasLevel := func(levels []string, want string) bool {
		for _, lvl := range levels {
			if lvl == want {
				return true
			}
		}
		return false
	}

	gotHighOnly := computePiModelLevels(defaultThinkingLevels(), highOnlyModel, false, activeXHigh)
	for _, lvl := range gotHighOnly {
		if lvl == "xhigh" || lvl == "max" {
			t.Fatalf("high-only model unexpectedly leaked %q: %v", lvl, gotHighOnly)
		}
	}
	gotXHigh := computePiModelLevels(defaultThinkingLevels(), xhighModel, false, activeXHigh)
	if gotXHigh[len(gotXHigh)-1] != "xhigh" {
		t.Fatalf("expected xhigh model to include xhigh, got %v", gotXHigh)
	}
	var decodedMasked piModelRecord
	if err := json.Unmarshal([]byte(`{"id":"masked-levels","provider":"openai","reasoning":true,"thinkingLevelMap":{"medium":null,"xhigh":null,"max":"max"}}`), &decodedMasked); err != nil {
		t.Fatal(err)
	}
	if decodedMasked.ThinkingLevelMap["medium"] != nil || decodedMasked.ThinkingLevelMap["xhigh"] != nil || decodedMasked.ThinkingLevelMap["max"] == nil {
		t.Fatalf("thinkingLevelMap JSON null decoding lost: %+v", decodedMasked.ThinkingLevelMap)
	}
	gotMasked := computePiModelLevels(defaultThinkingLevels(), decodedMasked, false, activeXHigh)
	if hasLevel(gotMasked, "medium") || hasLevel(gotMasked, "xhigh") || !hasLevel(gotMasked, "max") {
		t.Fatalf("thinkingLevelMap null/defined entries not honored: %v", gotMasked)
	}

	if got := clampThinkingLevel("xhigh", []string{"off", "low", "medium", "high"}); got != "high" {
		t.Fatalf("clampThinkingLevel down = %q, want high", got)
	}
	if got := clampThinkingLevel("medium", []string{"off", "high"}); got != "high" {
		t.Fatalf("clampThinkingLevel up = %q, want high", got)
	}
}

func TestPiRPCSupportsRpivQuestionsBtwAndUnknownUiFallback(t *testing.T) {
	piScript := `
import json, sys

for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"levels":["off","low","medium","high","xhigh"]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"model":{"provider":"openai","id":"gpt-5","reasoning":True},"thinkingLevel":"medium","isStreaming":False}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":True}]}}), flush=True)
    elif t == "prompt":
        prompt_text = msg.get("message", "")
        if prompt_text.startswith("/sidekick-btw "):
            q = prompt_text[len("/sidekick-btw "):]
            print(json.dumps({"type":"extension_ui_request","id":"n1","method":"notify","message":"__sidekick_btw__:" + json.dumps({"question": q, "answer": "这是旁白答案"}), "notifyType":"info"}), flush=True)
        else:
            print(json.dumps({"type":"agent_start"}), flush=True)
            # 1. Unknown third-party custom widget/dialog with empty body -> must auto-cancel without deadlock
            print(json.dumps({"type":"extension_ui_request","id":"unk-1","method":"custom_modal"}), flush=True)
            unk = json.loads(sys.stdin.readline())
            assert unk["type"] == "extension_ui_response" and unk["id"] == "unk-1" and unk["cancelled"] is True
            # 2. rpiv-ask-user-question single select with header, preview & "Type something."
            print(json.dumps({
                "type":"extension_ui_request",
                "id":"sel-1",
                "method":"select",
                "title":"[Scope] 选择目标模块？\n\n--- 1. Server preview ---\ngo runtime\n\n--- 2. Android preview ---\ncompose ui",
                "options":["1. Server — Go 后端","2. Android — 移动端","3. Type something."]
            }), flush=True)
            sel_ans = json.loads(sys.stdin.readline())
            assert sel_ans["id"] == "sel-1" and sel_ans["value"] == "1. Server — Go 后端"
            # 3. rpiv-ask-user-question multi-select input
            print(json.dumps({
                "type":"extension_ui_request",
                "id":"multi-1",
                "method":"input",
                "title":"[Checks] 要执行哪些检查？\n\n1. Go test — 竞态测试\n2. Lint — 静态检查\n\nEnter comma-separated numbers (e.g. \"1,3\"). Add \"; custom answer\" if needed.",
                "placeholder":"1,3; custom answer"
            }), flush=True)
            multi_ans = json.loads(sys.stdin.readline())
            assert multi_ans["id"] == "multi-1" and multi_ans["value"] == "1,2; fast"
            print(json.dumps({"type":"agent_end"}), flush=True)
`

	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{
		"pi": piScript,
	}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	ps, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := ps.SubscribeWindow(ctx, 0, 0, false)

	// /btw must rewrite to /sidekick-btw and settle to idle upon __sidekick_btw__ notify.
	if err := ps.SendPrompt(ctx, "/btw 架构怎么分层"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_ASSISTANT &&
			len(e.Message.Parts) > 0 && strings.Contains(e.Message.Parts[0].GetText().GetText(), "这是旁白答案")
	})
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})

	// Run questionnaire + unknown dialog flow.
	if err := ps.SendPrompt(ctx, "ask questions"); err != nil {
		t.Fatal(err)
	}
	selReq := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Request != nil && !e.Request.Resolved && e.Request.RequestId == "sel-1"
	})
	q1 := selReq.Request.Questions[0]
	if q1.Header != "Scope" || !q1.AllowCustomAnswer || len(q1.Options) != 2 {
		t.Fatalf("unexpected parsed rpiv select question: %+v", q1)
	}
	if q1.Options[0].Label != "Server" || q1.Options[0].Description != "Go 后端" || q1.Options[0].Preview != "go runtime" {
		t.Fatalf("unexpected option[0] metadata: %+v", q1.Options[0])
	}
	if err := ps.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{
		SessionId: ps.ID(),
		RequestId: "sel-1",
		Answers:   []*sidekickv1.RuntimeAnswer{{QuestionId: q1.Id, SelectedValues: []string{q1.Options[0].Id}}},
	}); err != nil {
		t.Fatal(err)
	}

	multiReq := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Request != nil && !e.Request.Resolved && e.Request.RequestId == "multi-1"
	})
	q2 := multiReq.Request.Questions[0]
	if q2.Header != "Checks" || !q2.MultiSelect || !q2.AllowCustomAnswer || len(q2.Options) != 2 {
		t.Fatalf("unexpected parsed rpiv multi-select question: %+v", q2)
	}
	if err := ps.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{
		SessionId: ps.ID(),
		RequestId: "multi-1",
		Answers:   []*sidekickv1.RuntimeAnswer{{QuestionId: q2.Id, SelectedValues: []string{"1", "2"}, CustomText: "fast"}},
	}); err != nil {
		t.Fatal(err)
	}

	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
}

func TestUserInputFeedbackFallbackAcrossRuntimes(t *testing.T) {
	codexScript := `
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"userAgent":"codex-test"}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"data":[{"id":"gpt-5.4","model":"gpt-5.4","displayName":"GPT-5.4","isDefault":True}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"thread":{"id":"th-fb"},"model":"gpt-5.4","reasoningEffort":"medium"}}), flush=True)
    elif m == "turn/start":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"turn":{"id":"tu-fb"}}}), flush=True)
        print(json.dumps({"method":"turn/started","params":{"turn":{"id":"tu-fb"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":55,"method":"item/tool/requestUserInput","params":{"questions":[{"id":"q-fb","header":"确认","question":"请输入","isOther":True,"options":[]}]}}), flush=True)
        ans = json.loads(sys.stdin.readline())
        assert ans["id"] == 55 and ans["result"]["answers"]["q-fb"]["answers"] == ["composer fallback"]
        print(json.dumps({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"tu-fb","status":"completed"}}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{
		"codex": codexScript,
	}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()

	cs, err := mgr.Start(ctx, "codex", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := cs.SubscribeWindow(ctx, 0, 0, false)
	_ = cs.SendPrompt(ctx, "trigger question")
	reqEv := waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Request != nil && !e.Request.Resolved && e.Request.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT
	})
	if err := cs.RespondRequest(ctx, &sidekickv1.RespondRuntimeRequest{
		SessionId: cs.ID(),
		RequestId: reqEv.Request.RequestId,
		Feedback:  "composer fallback",
	}); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
}

func TestMidTurnSteerPreservesDraftInPiAndQueuesInACP(t *testing.T) {
	piScript := `
import json, sys, time

for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"levels":["off","low","medium","high"]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"model":{"provider":"openai","id":"gpt-5","reasoning":True},"thinkingLevel":"medium","isStreaming":False}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"type":"response","id":msg["id"],"command":t,"success":True,"data":{"models":[{"id":"gpt-5","name":"GPT-5","provider":"openai","reasoning":True}]}}), flush=True)
    elif t == "prompt":
        txt = msg.get("message", "")
        if txt == "first":
            print(json.dumps({"type":"agent_start"}), flush=True)
            print(json.dumps({"type":"message_start","message":{"role":"assistant","model":"gpt-5"}}), flush=True)
            print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"partial stream"}}), flush=True)
        elif txt == "steer now":
            assert msg.get("streamingBehavior") == "steer"
            time.sleep(0.06)
            print(json.dumps({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":" + steered"}}), flush=True)
            print(json.dumps({"type":"message_end","message":{"id":"m-steer","role":"assistant","model":"gpt-5","stopReason":"stop","content":[{"type":"text","text":"partial stream + steered"}]}}), flush=True)
            print(json.dumps({"type":"agent_end"}), flush=True)
`
	acpScript := `
import json, sys, threading

active_prompt_id = None
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-steer-1","models":{"currentModelId":"gemini-3-pro","availableModels":[]}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-steer-1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"}]}}}), flush=True)
    elif m == "session/prompt":
        txt = msg["params"]["prompt"][0]["text"]
        if txt == "slow turn":
            active_prompt_id = msg["id"]
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"working..."}}}}), flush=True)
        else:
            # Native steer: mid-turn prompt is injected into the running turn and
            # the turn then ends, completing BOTH prompt RPCs (devin acp behavior).
            print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"steered: " + txt}}}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"stopReason":"end_turn"}}), flush=True)
            if active_prompt_id is not None:
                print(json.dumps({"jsonrpc":"2.0","id":active_prompt_id,"result":{"stopReason":"end_turn"}}), flush=True)
                active_prompt_id = None
    elif m == "session/cancel":
        assert "id" not in msg, f"session/cancel must be a notification, got {msg!r}"
        if active_prompt_id is not None:
            print(json.dumps({"jsonrpc":"2.0","id":active_prompt_id,"result":{"stopReason":"cancelled"}}), flush=True)
            active_prompt_id = None
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{
		"pi":          piScript,
		"antigravity": acpScript,
	}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	// 1. Pi preserves streamed draft text when steering mid-turn.
	ps, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	pCh := ps.SubscribeWindow(ctx, 0, 0, false)
	if err := ps.SendPrompt(ctx, "first"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, pCh, 4*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && strings.Contains(e.Draft.Text, "partial stream")
	})
	if err := ps.SendPrompt(ctx, "steer now"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, pCh, 4*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && e.Draft.Status == "已插队引导…" && strings.Contains(e.Draft.Text, "partial stream")
	})
	waitRuntimeEvent(t, pCh, 4*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})

	// 2. ACP advertises SupportsSteer; a mid-turn prompt is injected into the running turn (native steer, no cancel).
	as, err := mgr.Start(ctx, "agy", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	if !as.Config().SupportsSteer {
		t.Fatalf("expected acp SupportsSteer=true")
	}
	aCh := as.SubscribeWindow(ctx, 0, 0, false)
	if err := as.SendPrompt(ctx, "slow turn"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && strings.Contains(e.Draft.Text, "working...")
	})
	if err := as.SendPrompt(ctx, "pivot"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, aCh, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_ASSISTANT &&
			len(e.Message.Parts) > 0 && strings.Contains(e.Message.Parts[0].GetText().GetText(), "steered: pivot")
	})
}

func TestACPLoadReplayCapturedWhenHistoryUnavailable(t *testing.T) {
	acpScript := `
import json, sys, os

def upd(u):
    print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":u}}), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/load":
        assert msg["params"]["sessionId"] == "conv-load-1"
        upd({"sessionUpdate":"user_message_chunk","_meta":{"cognition.ai/clientMessageId":"u1"},"content":{"type":"text","text":"hello "}})
        upd({"sessionUpdate":"user_message_chunk","_meta":{"cognition.ai/clientMessageId":"u1"},"content":{"type":"text","text":"world"}})
        upd({"sessionUpdate":"agent_thought_chunk","messageId":"a1","content":{"type":"text","text":"think"}})
        upd({"sessionUpdate":"agent_message_chunk","messageId":"a1","content":{"type":"text","text":"answer "}})
        upd({"sessionUpdate":"tool_call","toolCallId":"tc-replay","title":"Read file","kind":"read","rawInput":{"path":"a.txt"}})
        upd({"sessionUpdate":"tool_call_update","toolCallId":"tc-replay","status":"completed","rawOutput":"file contents"})
        upd({"sessionUpdate":"agent_message_chunk","messageId":"a1","content":{"type":"text","text":"done"}})
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"conv-load-1","models":{"currentModelId":"devin-test","availableModels":[]}}}), flush=True)
    elif m == "session/new":
        open(os.path.join(os.getcwd(), "new-called"), "w").write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"unexpected-new"}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"devin": {Root: filepath.Join(tmp, "missing-devin.db")},
	})
	mgr := NewManager(filepath.Join(tmp, "state"), hist)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"devin": acpScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "devin", ws, "conv-load-1", "")
	if err != nil {
		t.Fatal(err)
	}
	msgs := sess.Messages(0, 50)
	if len(msgs) != 5 {
		t.Fatalf("expected 5 replayed committed messages, got %d: %+v", len(msgs), msgs)
	}
	if msgs[0].Role != sidekickv1.Role_ROLE_USER || msgs[0].Parts[0].GetText().GetText() != "hello world" {
		t.Fatalf("unexpected replayed user message: %+v", msgs[0])
	}
	if msgs[1].Role != sidekickv1.Role_ROLE_ASSISTANT || len(msgs[1].Parts) != 2 ||
		msgs[1].Parts[0].GetThinking().GetText() != "think" || msgs[1].Parts[1].GetText().GetText() != "answer " {
		t.Fatalf("unexpected replayed assistant message: %+v", msgs[1])
	}
	if msgs[2].Parts[0].GetToolCall().GetCallId() != "tc-replay" ||
		msgs[2].Parts[0].GetToolCall().GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED {
		t.Fatalf("unexpected replayed tool call: %+v", msgs[2])
	}
	if msgs[3].Parts[0].GetToolResult().GetOutput() != "file contents" {
		t.Fatalf("unexpected replayed tool result: %+v", msgs[3])
	}
	if msgs[4].Parts[0].GetText().GetText() != "done" || msgs[4].Id == msgs[1].Id {
		t.Fatalf("expected a distinct reply after the tool result: %+v", msgs[4])
	}
	if _, err := os.Stat(filepath.Join(ws, "new-called")); !os.IsNotExist(err) {
		t.Fatalf("successful session/load unexpectedly fell back to session/new")
	}
}

func TestACPLoadReplayIgnoredWhenCanonicalHistorySeeded(t *testing.T) {
	acpScript := `
import json, sys

def upd(u):
    print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":u}}), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/load":
        upd({"sessionUpdate":"user_message_chunk","messageId":"replay-u","content":{"type":"text","text":"duplicate user"}})
        upd({"sessionUpdate":"agent_message_chunk","messageId":"replay-a","content":{"type":"text","text":"duplicate assistant"}})
        upd({"sessionUpdate":"tool_call","toolCallId":"tc-replay","title":"Read file","kind":"read","rawInput":{"path":"a.txt"}})
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"conv-seeded"}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	seed := []*sidekickv1.Message{
		{
			Seq:   1,
			Id:    "seed-user",
			Role:  sidekickv1.Role_ROLE_USER,
			Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "seeded user"}}}},
		},
		{
			Seq:   2,
			Id:    "seed-assistant",
			Role:  sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "seeded assistant"}}}},
		},
	}

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := startACPRPC(ctx, StartSpec{
		SID:             "devin test-seeded i1",
		Tool:            "devin",
		Cwd:             ws,
		ResumeConvID:    "conv-seeded",
		InitialMessages: seed,
		CmdFactory:      makeFakeCmdFactory(map[string]string{"devin": acpScript}),
	})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = sess.Close()
	}()

	msgs := sess.Messages(0, 20)
	if len(msgs) != 2 {
		t.Fatalf("seeded history should suppress duplicate replay, got %d messages: %+v", len(msgs), msgs)
	}
	if msgs[0].Id != "seed-user" || msgs[1].Id != "seed-assistant" {
		t.Fatalf("canonical seeded messages changed: %+v", msgs)
	}
}

func writeRuntimeTestDevinDB(t *testing.T, dbPath, convID, cwd string) {
	t.Helper()
	db, err := sql.Open("sqlite", dbPath)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = db.Close()
	}()
	schema := `
	CREATE TABLE sessions (
		id TEXT PRIMARY KEY,
		working_directory TEXT NOT NULL,
		backend_type TEXT NOT NULL,
		model TEXT NOT NULL,
		agent_mode TEXT NOT NULL,
		created_at INTEGER NOT NULL,
		last_activity_at INTEGER NOT NULL,
		title TEXT,
		main_chain_id INTEGER,
		hidden INTEGER NOT NULL DEFAULT 0
	);
	CREATE TABLE message_nodes (
		row_id INTEGER PRIMARY KEY AUTOINCREMENT,
		session_id TEXT NOT NULL,
		node_id INTEGER NOT NULL,
		parent_node_id INTEGER,
		chat_message TEXT NOT NULL,
		created_at INTEGER NOT NULL
	);`
	if _, err := db.Exec(schema); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`INSERT INTO sessions VALUES (?, ?, 'local', 'devin-test', 'build', 1, 2, 'seeded', 2, 0)`, convID, cwd); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(`INSERT INTO message_nodes (session_id, node_id, parent_node_id, chat_message, created_at) VALUES
		(?, 1, NULL, '{"message_id":"db-u1","role":"user","content":"canonical user"}', 1),
		(?, 2, 1, '{"message_id":"db-a1","role":"assistant","content":"canonical assistant"}', 2)`, convID, convID); err != nil {
		t.Fatal(err)
	}
}

func TestACPManagerPreloadsCanonicalDevinHistoryBeforeReplay(t *testing.T) {
	acpScript := `
import json, sys

def upd(u):
    print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":u}}), flush=True)

for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/load":
        upd({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"replay duplicate user"}})
        upd({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replay duplicate assistant"}})
        upd({"sessionUpdate":"tool_call","toolCallId":"tc-replay","title":"Read file","kind":"read","rawInput":{"path":"a.txt"}})
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"devin-db-conv"}}), flush=True)
    elif m == "session/prompt":
        upd({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"live answer"}})
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"stopReason":"end_turn"}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	dbPath := filepath.Join(tmp, "sessions.db")
	writeRuntimeTestDevinDB(t, dbPath, "devin-db-conv", ws)
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"devin": {Root: dbPath},
	})
	mgr := NewManager(filepath.Join(tmp, "state"), hist)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"devin": acpScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "devin", ws, "devin-db-conv", "")
	if err != nil {
		t.Fatal(err)
	}
	msgs := sess.Messages(0, 20)
	if len(msgs) != 2 {
		t.Fatalf("expected exactly the canonical DB history, got %d messages: %+v", len(msgs), msgs)
	}
	if msgs[0].Id != "db-u1" || msgs[1].Id != "db-a1" {
		t.Fatalf("canonical DB messages were replaced by replay: %+v", msgs)
	}
	if msgs[0].Seq != 1 || msgs[1].Seq != 2 {
		t.Fatalf("canonical DB seq ordering changed: %+v", msgs)
	}

	ch := sess.SubscribeWindow(ctx, 0, 0, false)
	if err := sess.SendPrompt(ctx, "continue"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 4*time.Second, func(e Event) bool {
		return e.Message != nil && e.Message.Role == sidekickv1.Role_ROLE_ASSISTANT &&
			len(e.Message.Parts) > 0 && e.Message.Parts[0].GetText().GetText() == "live answer"
	})
	msgs = sess.Messages(0, 20)
	if len(msgs) != 4 || msgs[2].Seq != 3 || msgs[3].Seq != 4 {
		t.Fatalf("live messages did not continue canonical seq after resume: %+v", msgs)
	}
}

func TestACPLoadFailureDoesNotFallBackToSessionNew(t *testing.T) {
	acpScript := `
import json, sys, os
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/load":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32015,"message":"Session 'conv-busy' is already open in another process"}}), flush=True)
    elif m == "session/new":
        open(os.path.join(os.getcwd(), "new-called"), "w").write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"unexpected-new"}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"devin": {Root: filepath.Join(tmp, "missing-devin.db")},
	})
	mgr := NewManager(filepath.Join(tmp, "state"), hist)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"devin": acpScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "devin", ws, "conv-busy", "")
	if err == nil {
		if sess != nil {
			_ = sess.Close()
		}
		t.Fatal("expected session/load failure")
	}
	if !strings.Contains(err.Error(), "already open in another process") {
		t.Fatalf("load error did not preserve agent failure detail: %v", err)
	}
	if _, statErr := os.Stat(filepath.Join(ws, "new-called")); !os.IsNotExist(statErr) {
		t.Fatalf("failed session/load unexpectedly fell back to session/new")
	}
}

func TestCodexResumeAcceptsThreadObjectResponse(t *testing.T) {
	codexScript := `
import json, sys, os
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"userAgent":"codex-test"}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"data":[]}}), flush=True)
    elif m == "thread/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"thread":{"id":"codex-existing"}}}), flush=True)
    elif m == "thread/start":
        open(os.path.join(os.getcwd(), "new-called"), "w").write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"thread":{"id":"unexpected-new"}}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"codex": {Root: filepath.Join(tmp, "missing-codex")},
	})
	mgr := NewManager(filepath.Join(tmp, "state"), hist)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"codex": codexScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "codex", ws, "codex-existing", "")
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = sess.Close() }()
	if got := sess.ProtoSession().GetConversation().GetId(); got != "codex-existing" {
		t.Fatalf("resumed conversation id = %q", got)
	}
	if _, statErr := os.Stat(filepath.Join(ws, "new-called")); !os.IsNotExist(statErr) {
		t.Fatalf("successful thread/resume unexpectedly fell back to thread/start")
	}
}

func TestCodexResumeFailureDoesNotFallBackToThreadStart(t *testing.T) {
	codexScript := `
import json, sys, os
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"userAgent":"codex-test"}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"data":[]}}), flush=True)
    elif m == "thread/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32000,"message":"thread is already active in another process"}}), flush=True)
    elif m == "thread/start":
        open(os.path.join(os.getcwd(), "new-called"), "w").write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"thread":{"id":"unexpected-new"}}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"codex": {Root: filepath.Join(tmp, "missing-codex")},
	})
	mgr := NewManager(filepath.Join(tmp, "state"), hist)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"codex": codexScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "codex", ws, "codex-busy", "")
	if err == nil {
		if sess != nil {
			_ = sess.Close()
		}
		t.Fatal("expected thread/resume failure")
	}
	if !strings.Contains(err.Error(), "already active in another process") {
		t.Fatalf("resume error did not preserve agent failure detail: %v", err)
	}
	if _, statErr := os.Stat(filepath.Join(ws, "new-called")); !os.IsNotExist(statErr) {
		t.Fatalf("failed thread/resume unexpectedly fell back to thread/start")
	}
}

type pagingTestParser struct {
	total int
}

func (p pagingTestParser) Provider() string { return "test" }
func (p pagingTestParser) Roots(history.ToolCfg) []string {
	return nil
}
func (p pagingTestParser) List(context.Context, string) ([]*sidekickv1.HistoryEntry, error) {
	return nil, nil
}
func (p pagingTestParser) Find(context.Context, string, string) (history.Handle, error) {
	return history.Handle{}, nil
}
func (p pagingTestParser) Messages(_ context.Context, _ history.Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	// Match the provider contract: zero cursors return the newest page.
	end := uint64(p.total)
	if beforeSeq > 0 && beforeSeq <= end {
		end = beforeSeq - 1
	}
	start := afterSeq + 1
	more := false
	if end >= start && end-start+1 > uint64(limit) {
		more = true
		if afterSeq > 0 {
			end = afterSeq + uint64(limit)
		} else {
			start = end - uint64(limit) + 1
		}
	}
	var out []*sidekickv1.Message
	for seq := start; seq <= end; seq++ {
		out = append(out, &sidekickv1.Message{Seq: seq, Id: fmt.Sprintf("m%d", seq)})
	}
	return out, more, nil
}
func (p pagingTestParser) Watch(context.Context, history.Handle) (<-chan history.Event, error) {
	return nil, nil
}

func TestLoadAllHistoryMessagesPagesPastSinglePageLimit(t *testing.T) {
	for _, total := range []int{0, 1, 500, 501, 805, 1201} {
		msgs, err := loadAllHistoryMessages(context.Background(), pagingTestParser{total: total}, history.Handle{})
		if err != nil || len(msgs) != total {
			t.Fatalf("want %d messages, got %d, err=%v", total, len(msgs), err)
		}
		for i, m := range msgs {
			if m.Seq != uint64(i+1) {
				t.Fatalf("message %d has seq %d", i, m.Seq)
			}
		}
		b := newTestBase(t)
		b.seedMessages(msgs)
		b.appendMessage(sidekickv1.Role_ROLE_USER, "prompt", "", textPart("continue"))
		b.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "answer", "", textPart("done"))
		delta := b.Messages(uint64(total), 10)
		if len(delta) != 2 || delta[0].Id != "prompt" || delta[1].Id != "answer" {
			t.Fatalf("bad resume after %d: %v", total, delta)
		}
	}
}

type stubRuntimeSession struct {
	id   string
	tool string
	cwd  string
	conv string
}

func (s *stubRuntimeSession) ID() string   { return s.id }
func (s *stubRuntimeSession) Tool() string { return s.tool }
func (s *stubRuntimeSession) Cwd() string  { return s.cwd }
func (s *stubRuntimeSession) ProtoSession() *sidekickv1.Session {
	ps := &sidekickv1.Session{Id: s.id, Tool: s.tool, Cwd: s.cwd, Backend: sidekickv1.Backend_BACKEND_RPC, Live: true}
	if s.conv != "" {
		ps.Conversation = &sidekickv1.Conversation{Id: s.conv, Provider: s.tool, Resumable: true}
	}
	return ps
}
func (s *stubRuntimeSession) Config() *sidekickv1.SessionConfig { return nil }
func (s *stubRuntimeSession) SetConfig(context.Context, *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	return nil, nil
}
func (s *stubRuntimeSession) SendPrompt(context.Context, string) error { return nil }
func (s *stubRuntimeSession) Compact(context.Context, string) error    { return nil }
func (s *stubRuntimeSession) Interrupt(context.Context) error          { return nil }
func (s *stubRuntimeSession) RespondRequest(context.Context, *sidekickv1.RespondRuntimeRequest) error {
	return nil
}
func (s *stubRuntimeSession) Messages(uint64, uint32) []*sidekickv1.Message { return nil }
func (s *stubRuntimeSession) MessagesPage(uint64, uint64, uint32) ([]*sidekickv1.Message, bool, uint64) {
	return nil, false, 0
}
func (s *stubRuntimeSession) PendingRequests() []*sidekickv1.RuntimeRequest { return nil }
func (s *stubRuntimeSession) LatestUserSeq() uint64                         { return 0 }
func (s *stubRuntimeSession) SubscribeWindow(_ context.Context, _ uint64, _ uint32, _ bool) <-chan Event {
	ch := make(chan Event)
	close(ch)
	return ch
}
func (s *stubRuntimeSession) Close() error { return nil }

func TestManagerStartReusesLiveConversation(t *testing.T) {
	tmp := t.TempDir()
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	defer mgr.CloseAll()

	existing := &stubRuntimeSession{
		id:   "devin abc123 existing",
		tool: "devin",
		cwd:  tmp,
		conv: "tranquil-bandana",
	}
	mgr.mu.Lock()
	mgr.sessions[existing.id] = existing
	mgr.mu.Unlock()

	mgr.WithCommandFactory(func(context.Context, string, string, []string, map[string]string) (*exec.Cmd, error) {
		t.Fatal("resume must reuse the live conversation instead of spawning a duplicate")
		return nil, nil
	})

	got, err := mgr.Start(context.Background(), "devin", tmp, "tranquil-bandana", "")
	if err != nil {
		t.Fatalf("Start returned error: %v", err)
	}
	if got != existing {
		t.Fatalf("Start did not reuse existing conversation session: got %#v want %#v", got, existing)
	}
}

func TestSessionBaseProtoSessionActivity(t *testing.T) {
	b := newSessionBase(StartSpec{
		SID:  "pi test",
		Tool: "pi",
		Cwd:  t.TempDir(),
	}, sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED)

	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("initial activity = %v, want IDLE", ps.Activity)
	}

	b.setRunning(true)
	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING || ps.ActivitySinceUnixMs <= 0 {
		t.Fatalf("running activity = (%v, since=%d), want WORKING", ps.Activity, ps.ActivitySinceUnixMs)
	}

	b.openRequest(&sidekickv1.RuntimeRequest{
		RequestId: "in-1",
		Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT,
		Questions: []*sidekickv1.RuntimeQuestion{{Id: "q1", Question: "Choose"}},
	})
	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT || !strings.Contains(ps.StatusText, "1 个问题") {
		t.Fatalf("input activity = (%v, %q), want WAITING_INPUT", ps.Activity, ps.StatusText)
	}

	// Approval takes precedence over user input.
	b.openRequest(&sidekickv1.RuntimeRequest{
		RequestId: "ap-1",
		Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
		ToolName:  "bash",
	})
	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_APPROVAL || !strings.Contains(ps.StatusText, "bash") {
		t.Fatalf("approval activity = (%v, %q), want WAITING_APPROVAL", ps.Activity, ps.StatusText)
	}

	b.resolveRequest("ap-1")
	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT {
		t.Fatalf("after approval resolved = %v, want WAITING_INPUT", ps.Activity)
	}

	b.resolveRequest("in-1")
	b.setRunning(false)
	if ps := b.ProtoSession(); ps.Activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE {
		t.Fatalf("after idle = %v, want IDLE", ps.Activity)
	}
}

func TestACPInterruptCommitsPartialReplyImmediately(t *testing.T) {
	acpScript := `
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-partial-1","models":{"currentModelId":"gemini-3-pro","availableModels":[]}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-partial-1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"}]}}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial answer"}}}}), flush=True)
    elif m == "session/cancel":
        # Deliberately never answer the prompt: the phone must not wait for it.
        pass
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"antigravity": acpScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	sess, err := mgr.Start(ctx, "agy", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := sess.SubscribeWindow(ctx, 0, 0, false)
	if err := sess.SendPrompt(ctx, "do slow task"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active && strings.Contains(e.Draft.Text, "partial answer")
	})

	if err := sess.Interrupt(context.Background()); err != nil {
		t.Fatalf("Interrupt failed: %v", err)
	}

	var committed string
	waitRuntimeEvent(t, ch, 2*time.Second, func(e Event) bool {
		if e.Message == nil || e.Message.Role != sidekickv1.Role_ROLE_ASSISTANT {
			return false
		}
		for _, p := range e.Message.Parts {
			committed += p.GetText().GetText()
		}
		return true
	})
	if !strings.Contains(committed, "partial answer") {
		t.Fatalf("partial reply not committed on stop: %q", committed)
	}
	waitRuntimeEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && !e.Draft.Active
	})
	if sess.Config().GetIsRunning() {
		t.Fatal("session still running after ACP stop")
	}
}

func TestACPInterruptSendsNotificationWithoutBlockingAndCancelsPermission(t *testing.T) {
	acpScript := `
import json, sys, os

ws = os.getcwd()
active_prompt_id = None
perm_cancelled = False
cancel_notified = False

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-int-1","models":{"currentModelId":"gemini-3-pro","availableModels":[]}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-int-1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"}]}}}), flush=True)
    elif m == "session/prompt":
        active_prompt_id = msg["id"]
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"analyzing"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":"perm-acp-1","method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc-1","title":"Run bash","kind":"execute","rawInput":{"command":"sleep 5"}},"options":[{"optionId":"opt-allow","kind":"allow_once","name":"Allow"},{"optionId":"opt-deny","kind":"reject_once","name":"Deny"}]}}), flush=True)
    elif "id" in msg and msg["id"] == "perm-acp-1":
        outcome = msg.get("result", {}).get("outcome", {}).get("outcome")
        if outcome == "cancelled":
            perm_cancelled = True
    elif m == "session/cancel":
        # Real ACP notification: no id, no response emitted.
        assert "id" not in msg, f"session/cancel must be notification without id, got {msg!r}"
        cancel_notified = True
    if perm_cancelled and cancel_notified and active_prompt_id is not None:
        with open(os.path.join(ws, "acp-interrupted"), "w") as f:
            f.write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":active_prompt_id,"result":{"stopReason":"cancelled"}}), flush=True)
        active_prompt_id = None
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"antigravity": acpScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	sess, err := mgr.Start(ctx, "agy", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := sess.SubscribeWindow(ctx, 0, 0, false)

	if err := sess.SendPrompt(ctx, "do slow task"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		return e.Request != nil && e.Request.RequestId != ""
	})

	intDone := make(chan error, 1)
	go func() {
		// Unbounded background ctx intentionally verifies Interrupt does not hang waiting for JSON-RPC reply.
		intDone <- sess.Interrupt(context.Background())
	}()
	select {
	case err := <-intDone:
		if err != nil {
			t.Fatalf("Interrupt failed: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("ACP Interrupt blocked waiting for a response to session/cancel")
	}

	if pending := sess.PendingRequests(); len(pending) != 0 {
		t.Fatalf("expected 0 pending requests after Interrupt, got %d", len(pending))
	}

	var sawFailedMsg bool
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		if e.Message != nil {
			for _, p := range e.Message.Parts {
				if strings.Contains(p.GetText().GetText(), "[发送失败]") {
					sawFailedMsg = true
				}
			}
		}
		return e.Config != nil && !e.Config.IsRunning
	})
	if sawFailedMsg {
		t.Fatal("unexpected [发送失败] message emitted on cancelled ACP prompt")
	}
	waitForRuntimeFile(t, filepath.Join(ws, "acp-interrupted"), time.Second)
}

func TestCodexInterruptDuringStartupRaceAndPendingApproval(t *testing.T) {
	codexScript := `
import json, sys, time, os

ws = os.getcwd()
turn_idx = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{}}), flush=True)
    elif m == "model/list":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"data":[{"id":"gpt-5.4","model":"gpt-5.4","isDefault":True,"supportedReasoningEfforts":[{"reasoningEffort":"medium"}]}]}}), flush=True)
    elif m == "thread/start":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"thread":{"id":"th-race"},"model":"gpt-5.4","reasoningEffort":"medium","approvalPolicy":"on-request"}}), flush=True)
    elif m == "turn/start":
        turn_idx += 1
        tid = f"turn-race-{turn_idx}"
        if turn_idx == 1:
            # Delay turn/start reply so Interrupt runs while turnID == "".
            time.sleep(0.25)
            print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"turn":{"id":tid}}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":tid}}}), flush=True)
        else:
            print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"turn":{"id":tid}}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":tid}}}), flush=True)
            print(json.dumps({"jsonrpc":"2.0","id":"codex-perm-1","method":"item/commandExecution/requestApproval","params":{"itemId":"item-1","command":"ls"}}), flush=True)
    elif "id" in msg and msg["id"] == "codex-perm-1":
        if msg.get("result", {}).get("decision") == "cancel":
            with open(os.path.join(ws, "codex-perm-cancelled"), "w") as f:
                f.write("yes")
    elif m == "turn/interrupt":
        tid = msg.get("params", {}).get("turnId", "")
        with open(os.path.join(ws, f"interrupt-{tid}"), "w") as f:
            f.write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"status":"interrupted"}}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{"codex": codexScript}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	sess, err := mgr.Start(ctx, "codex", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	ch := sess.SubscribeWindow(ctx, 0, 0, false)

	// Case 1: Interrupt while turn/start hasn't returned turnID yet.
	sendErr := make(chan error, 1)
	go func() {
		sendErr <- sess.SendPrompt(ctx, "race prompt")
	}()
	waitRuntimeEvent(t, ch, 2*time.Second, func(e Event) bool {
		return e.Draft != nil && e.Draft.Active
	})
	if err := sess.Interrupt(ctx); err != nil {
		t.Fatalf("Interrupt during turn/start race failed: %v", err)
	}
	if err := <-sendErr; err != nil {
		t.Fatalf("SendPrompt failed: %v", err)
	}
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
	if _, err := os.Stat(filepath.Join(ws, "interrupt-turn-race-1")); err != nil {
		t.Fatalf("deferred turn/interrupt never fired once turnID arrived: %v", err)
	}

	// Case 2: Interrupt cancels pending approval before sending turn/interrupt.
	if err := sess.SendPrompt(ctx, "approval prompt"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		return e.Request != nil && e.Request.RequestId != ""
	})
	if err := sess.Interrupt(ctx); err != nil {
		t.Fatalf("Interrupt with pending approval failed: %v", err)
	}
	if pending := sess.PendingRequests(); len(pending) != 0 {
		t.Fatalf("expected 0 pending requests after Codex Interrupt, got %d", len(pending))
	}
	waitRuntimeEvent(t, ch, 3*time.Second, func(e Event) bool {
		return e.Config != nil && !e.Config.IsRunning
	})
	if _, err := os.Stat(filepath.Join(ws, "codex-perm-cancelled")); err != nil {
		t.Fatalf("expected Codex approval cancellation response: %v", err)
	}
}

func TestClaudeAndPiInterruptCancelPendingRequests(t *testing.T) {
	claudeScript := `
import json, sys, os

ws = os.getcwd()
denied_perm = False
got_interrupt = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    t = msg.get("type")
    if t == "control_request":
        req = msg.get("request", {})
        sub = req.get("subtype")
        if sub == "initialize":
            print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{"models":[]}}}), flush=True)
        elif sub == "interrupt":
            got_interrupt = True
            print(json.dumps({"type":"control_response","response":{"subtype":"success","request_id":msg["request_id"],"response":{}}}), flush=True)
            print(json.dumps({"type":"result","subtype":"success","result":""}), flush=True)
    elif t == "user":
        print(json.dumps({"type":"control_request","request_id":"cl-perm-1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"pwd"}}}), flush=True)
    elif t == "control_response":
        resp = msg.get("response", {})
        if resp.get("request_id") == "cl-perm-1" and resp.get("response", {}).get("behavior") == "deny":
            denied_perm = True
    if denied_perm and got_interrupt:
        with open(os.path.join(ws, "claude-ok"), "w") as f:
            f.write("yes")
`
	piScript := `
import json, sys, os

ws = os.getcwd()
ui_cancelled = False
got_abort = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off","high"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"thinkingLevel":"high","isStreaming":False,"sessionId":"pi-int-1"}}), flush=True)
    elif t == "prompt" and msg.get("message") == "hi":
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"extension_ui_request","id":"pi-ui-1","method":"confirm","title":"Run?","message":"pwd"}), flush=True)
    elif t == "extension_ui_response" and msg.get("id") == "pi-ui-1" and msg.get("cancelled") is True:
        ui_cancelled = True
    elif t == "abort":
        got_abort = True
        print(json.dumps({"type":"agent_end"}), flush=True)
    if ui_cancelled and got_abort:
        with open(os.path.join(ws, "pi-ok"), "w") as f:
            f.write("yes")
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(ws, 0o755)
	mgr := NewManager(filepath.Join(tmp, "state"), nil)
	mgr.WithCommandFactory(makeFakeCmdFactory(map[string]string{
		"claude": claudeScript,
		"pi":     piScript,
	}))
	defer mgr.CloseAll()

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	// 1. Claude
	cs, err := mgr.Start(ctx, "claude", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	cCh := cs.SubscribeWindow(ctx, 0, 0, false)
	if err := cs.SendPrompt(ctx, "hi"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, cCh, 3*time.Second, func(e Event) bool { return e.Request != nil })
	if err := cs.Interrupt(ctx); err != nil {
		t.Fatalf("Claude Interrupt failed: %v", err)
	}
	if len(cs.PendingRequests()) != 0 {
		t.Fatalf("Claude pending requests not cleared")
	}
	waitRuntimeEvent(t, cCh, 3*time.Second, func(e Event) bool { return e.Config != nil && !e.Config.IsRunning })
	waitForRuntimeFile(t, filepath.Join(ws, "claude-ok"), time.Second)

	// 2. Pi
	ps, err := mgr.Start(ctx, "pi", ws, "", "")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := ps.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		RuntimeMode: sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED,
	}); err != nil {
		t.Fatal(err)
	}
	pCh := ps.SubscribeWindow(ctx, 0, 0, false)
	if err := ps.SendPrompt(ctx, "hi"); err != nil {
		t.Fatal(err)
	}
	waitRuntimeEvent(t, pCh, 3*time.Second, func(e Event) bool { return e.Request != nil })
	if err := ps.Interrupt(ctx); err != nil {
		t.Fatalf("Pi Interrupt failed: %v", err)
	}
	if len(ps.PendingRequests()) != 0 {
		t.Fatalf("Pi pending requests not cleared")
	}
	waitRuntimeEvent(t, pCh, 3*time.Second, func(e Event) bool { return e.Config != nil && !e.Config.IsRunning })
	waitForRuntimeFile(t, filepath.Join(ws, "pi-ok"), time.Second)
}

type bulkHistoryParser struct{ pagingTestParser }

func (bulkHistoryParser) AllMessages(context.Context, history.Handle) ([]*sidekickv1.Message, error) {
	return []*sidekickv1.Message{{Seq: 1, Id: "bulk"}}, nil
}

func TestResumeUsesBulkHistoryReader(t *testing.T) {
	msgs, err := loadAllHistoryMessages(context.Background(), bulkHistoryParser{}, history.Handle{})
	if err != nil || len(msgs) != 1 || msgs[0].Id != "bulk" {
		t.Fatalf("unexpected history: %v %v", msgs, err)
	}
}
