package bridge

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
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

func TestHelperBridgeAgentProcess(_ *testing.T) {
	if os.Getenv("GO_WANT_BRIDGE_AGENT") != "1" {
		return
	}
	script := os.Getenv("SIDEKICK_BRIDGE_SCRIPT")
	cmd := exec.Command("python3", "-u", "-c", script)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		os.Exit(1)
	}
	os.Exit(0)
}

func TestRemoteHandlerRPCRoundTripAndReconnectReplay(t *testing.T) {
	piScript := `
import json, sys
cur_model = {"id": "deepseek/deepseek-v4.1-flash", "name": "DeepSeek V4.1", "provider": "commandcode", "reasoning": True}
cur_thinking = "high"
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off","low","medium","high","max"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[cur_model]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"model":cur_model,"thinkingLevel":cur_thinking,"isStreaming":False,"sessionId":"pi-br-1"}}), flush=True)
    elif t == "set_thinking_level":
        cur_thinking = msg["level"]
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{}}), flush=True)
    elif t == "prompt":
        txt = msg.get("message", "")
        if txt.startswith("/sidekick-mode"):
            continue
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"extension_ui_request","id":"req-bridge-1","method":"confirm","title":"允许执行 bash？","message":"pwd"}), flush=True)
        resp = json.loads(sys.stdin.readline())
        assert resp["id"] == "req-bridge-1"
        reply = "已执行(" + cur_thinking + "):" + str(resp.get("confirmed"))
        print(json.dumps({"type":"message_end","message":{"id":"m-br-1","role":"assistant","model":cur_model["id"],"content":[{"type":"text","text":reply}]}}), flush=True)
        print(json.dumps({"type":"agent_settled"}), flush=True)
`

	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"pi"}
	cfg.ToolRuntimeModes = map[string]string{"pi": "approval-required"}
	cfg.StateDir = filepath.Join(tmp, "state")
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer svc.Close()

	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, tool, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		if tool != "pi" {
			return nil, fmt.Errorf("unexpected tool %s", tool)
		}
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+piScript)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})

	var mu sync.Mutex
	sent := make(chan *sidekickv1.Frame, 64)
	rh := NewRemoteHandler(svc, "bridge-test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		mu.Lock()
		defer mu.Unlock()
		sent <- f
		return nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 1,
		Body: &sidekickv1.Frame_StartSession{
			StartSession: &sidekickv1.StartSessionRequest{Tool: "pi", Cwd: ws},
		},
	})
	var sid string
	waitFrame := func(pred func(*sidekickv1.Frame) bool) *sidekickv1.Frame {
		timer := time.NewTimer(4 * time.Second)
		defer timer.Stop()
		for {
			select {
			case f := <-sent:
				if pred(f) {
					return f
				}
			case <-timer.C:
				t.Fatal("timed out waiting for bridge frame")
			}
		}
	}
	startResp := waitFrame(func(f *sidekickv1.Frame) bool { return f.ReplyTo == 1 })
	sess := startResp.GetSessionStarted().GetSession()
	if sess == nil || sess.Backend != sidekickv1.Backend_BACKEND_RPC {
		t.Fatalf("expected BACKEND_RPC session, got %+v", sess)
	}
	sid = sess.Id

	announceChatIdentity(ctx, t, rh, "phone-1")
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   2,
		Body: &sidekickv1.Frame_Subscribe{Subscribe: &sidekickv1.SubscribeRequest{SessionId: sid, Streams: []sidekickv1.Stream{sidekickv1.Stream_STREAM_MESSAGES}}},
	})
	waitFrame(func(f *sidekickv1.Frame) bool { return f.ReplyTo == 2 })

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 3,
		Body: &sidekickv1.Frame_SetSessionConfig{SetSessionConfig: &sidekickv1.SetSessionConfigRequest{
			SessionId:     sid,
			ThinkingLevel: "max",
		}},
	})
	cfgResp := waitFrame(func(f *sidekickv1.Frame) bool { return f.ReplyTo == 3 })
	if cfgResp.GetSessionConfig_().GetThinkingLevel() != "max" {
		t.Fatalf("expected thinking=max, got %+v", cfgResp.GetSessionConfig_())
	}

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   4,
		Body: &sidekickv1.Frame_Input{Input: &sidekickv1.InputRequest{SessionId: sid, Text: "检查 pwd", Submit: true}},
	})
	reqEv := waitFrame(func(f *sidekickv1.Frame) bool {
		return f.GetEvent().GetRuntimeRequest() != nil && !f.GetEvent().GetRuntimeRequest().Resolved
	})

	rh.DropPeer("phone-1")
	announceChatIdentity(ctx, t, rh, "phone-1")
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   5,
		Body: &sidekickv1.Frame_Subscribe{Subscribe: &sidekickv1.SubscribeRequest{SessionId: sid, AfterSeq: 1}},
	})
	replayEv := waitFrame(func(f *sidekickv1.Frame) bool {
		return f.GetEvent().GetRuntimeRequest() != nil && f.GetEvent().GetRuntimeRequest().RequestId == reqEv.GetEvent().GetRuntimeRequest().RequestId && !f.GetEvent().GetRuntimeRequest().Resolved
	})
	if replayEv.GetEvent().GetRuntimeRequest().RequestId == "" {
		t.Fatal("expected replayed pending request")
	}

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 6,
		Body: &sidekickv1.Frame_RespondRuntimeRequest{RespondRuntimeRequest: &sidekickv1.RespondRuntimeRequest{
			SessionId: sid,
			RequestId: reqEv.GetEvent().GetRuntimeRequest().RequestId,
			Decision:  "accept",
		}},
	})
	msgEv := waitFrame(func(f *sidekickv1.Frame) bool {
		return f.GetEvent().GetMessage() != nil && f.GetEvent().GetMessage().Id == "m-br-1"
	})
	if msgEv.GetEvent().GetMessage().Parts[0].GetText().GetText() != "已执行(max):True" {
		t.Fatalf("unexpected RPC answer: %+v", msgEv.GetEvent().GetMessage())
	}
}

func TestRemoteHandlerStartSessionReportsACPLoadFailure(t *testing.T) {
	devinScript := `
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/load":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32015,"message":"Session 'conv-busy' is already open in another process"}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"unexpected-new"}}), flush=True)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"devin"}
	cfg.StateDir = filepath.Join(tmp, "state")
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer svc.Close()
	hist := history.NewRegistry(map[string]history.ToolCfg{
		"devin": {Root: filepath.Join(tmp, "missing-devin.db")},
	})
	svc.Runtime = runtime.NewManager(filepath.Join(tmp, "runtime-state"), hist)

	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, tool, cwd string, _ []string, _ map[string]string) (*exec.Cmd, error) {
		if tool != "devin" {
			return nil, fmt.Errorf("unexpected tool %s", tool)
		}
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		cmd.Env = append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+devinScript)
		return cmd, nil
	})

	sent := make(chan *sidekickv1.Frame, 8)
	rh := NewRemoteHandler(svc, "bridge-test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		sent <- f
		return nil
	})
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 1,
		Body: &sidekickv1.Frame_StartSession{
			StartSession: &sidekickv1.StartSessionRequest{Tool: "devin", Cwd: ws, ResumeConversationId: "conv-busy"},
		},
	})

	timer := time.NewTimer(4 * time.Second)
	defer timer.Stop()
	for {
		select {
		case f := <-sent:
			if f.ReplyTo != 1 {
				continue
			}
			errMsg := f.GetError()
			if errMsg == nil {
				t.Fatalf("expected error frame, got %+v", f.Body)
			}
			if errMsg.Code != sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE {
				t.Fatalf("expected UNAVAILABLE, got %+v", errMsg)
			}
			if !strings.Contains(errMsg.Message, "already open in another process") {
				t.Fatalf("agent load failure detail missing from remote error: %q", errMsg.Message)
			}
			return
		case <-timer.C:
			t.Fatal("timed out waiting for start-session error frame")
		}
	}
}

func TestRemoteHandlerNotifyOnlySubscriptionFiltersContent(t *testing.T) {
	piScript := `
import json, sys
cur_model = {"id": "m", "name": "M", "provider": "p", "reasoning": True}
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["high"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[cur_model]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"model":cur_model,"thinkingLevel":"high","isStreaming":False,"sessionId":"pi-nt-1"}}), flush=True)
    elif t == "prompt":
        txt = msg.get("message", "")
        if txt.startswith("/sidekick-mode"):
            continue
        print(json.dumps({"type":"agent_start"}), flush=True)
        print(json.dumps({"type":"message_end","message":{"id":"m-nt-1","role":"assistant","model":"m","content":[{"type":"text","text":"done"}]}}), flush=True)
        print(json.dumps({"type":"agent_settled"}), flush=True)
`

	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"pi"}
	cfg.ToolRuntimeModes = map[string]string{"pi": "approval-required"}
	cfg.StateDir = filepath.Join(tmp, "state")
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")

	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer svc.Close()

	exe, _ := os.Executable()
	svc.Runtime.WithCommandFactory(func(ctx context.Context, _, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+piScript)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})

	sent := make(chan *sidekickv1.Frame, 256)
	rh := NewRemoteHandler(svc, "bridge-test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		sent <- f
		return nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 1,
		Body: &sidekickv1.Frame_StartSession{
			StartSession: &sidekickv1.StartSessionRequest{Tool: "pi", Cwd: ws},
		},
	})
	waitFrame := func(pred func(*sidekickv1.Frame) bool) *sidekickv1.Frame {
		timer := time.NewTimer(4 * time.Second)
		defer timer.Stop()
		for {
			select {
			case f := <-sent:
				if pred(f) {
					return f
				}
			case <-timer.C:
				t.Fatal("timed out waiting for bridge frame")
			}
		}
	}
	startResp := waitFrame(func(f *sidekickv1.Frame) bool { return f.ReplyTo == 1 })
	sess := startResp.GetSessionStarted().GetSession()
	if sess == nil {
		t.Fatal("expected session")
	}
	sid := sess.Id

	// Notify-only subscription: lifecycle signals without content streams.
	announceChatIdentity(ctx, t, rh, "phone-1")
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 2,
		Body: &sidekickv1.Frame_Subscribe{Subscribe: &sidekickv1.SubscribeRequest{
			SessionId: sid,
			Streams:   []sidekickv1.Stream{sidekickv1.Stream_STREAM_NOTIFY},
		}},
	})
	waitFrame(func(f *sidekickv1.Frame) bool { return f.ReplyTo == 2 })

	// Drain the initial config replay, then drive a full turn.
	deadline := time.Now().Add(1500 * time.Millisecond)
	for time.Now().Before(deadline) {
		select {
		case <-sent:
		default:
			time.Sleep(10 * time.Millisecond)
		}
	}
	for len(sent) > 0 {
		<-sent
	}

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   3,
		Body: &sidekickv1.Frame_Input{Input: &sidekickv1.InputRequest{SessionId: sid, Text: "hi", Submit: true}},
	})

	// Collect every session event for a window after the turn completes.
	var gotConfig, gotMessage, gotDraft bool
	collect := time.NewTimer(2500 * time.Millisecond)
	for {
		select {
		case f := <-sent:
			ev := f.GetEvent()
			if ev == nil {
				continue
			}
			if ev.GetConfigUpdated() != nil {
				gotConfig = true
			}
			if ev.GetMessage() != nil {
				gotMessage = true
			}
			if ev.GetDraft() != nil {
				gotDraft = true
			}
		case <-collect.C:
			goto done
		}
	}
done:
	if !gotConfig {
		t.Error("notify-only subscription must forward config_updated events")
	}
	if gotMessage {
		t.Error("notify-only subscription must not forward message events")
	}
	if gotDraft {
		t.Error("notify-only subscription must not forward streaming drafts")
	}
}

func TestLegacyTmuxPiSetSessionConfigOverlaysStaleSnapshot(t *testing.T) {
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	stateDir := filepath.Join(tmp, "state")
	_ = os.MkdirAll(stateDir, 0o755)

	sessionID, err := sid.SID("pi", ws, "")
	if err != nil {
		t.Fatal(err)
	}
	ctrlPath := filepath.Join(tmp, "pi-ctrl.json")
	snapPath := siblingControlFile(ctrlPath, ".state.json")
	snapJSON := `{
		"model": "gpt-5",
		"thinkingLevel": "high",
		"availableThinkingLevels": ["off","low","medium","high","max"],
		"availableModels": [
			{"id":"gpt-5","provider":"openai","name":"GPT-5","reasoning":true,"thinkingLevels":["off","low","medium","high","max"]}
		]
	}`
	if err := os.WriteFile(snapPath, []byte(snapJSON), 0o600); err != nil {
		t.Fatal(err)
	}
	rec := state.Record{
		Key:  sessionID,
		Tool: "pi",
		Cwd:  ws,
		Conversation: &state.Conversation{
			ID:   "conv-legacy-pi",
			Data: map[string]any{"control": ctrlPath},
		},
	}
	if err := state.Save(stateDir, rec); err != nil {
		t.Fatal(err)
	}

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"pi"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer svc.Close()
	svc.Tmux = &fakeMux{
		sessions: map[string]mux.Session{
			sessionID: {ID: sessionID, Tool: "pi", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
	}
	svc.Zellij = nil

	updated, err := svc.SetSessionConfig(context.Background(), "phone-1", &sidekickv1.SetSessionConfigRequest{
		SessionId:     sessionID,
		ThinkingLevel: "max",
	})
	if err != nil {
		t.Fatalf("SetSessionConfig: %v", err)
	}
	if updated.GetThinkingLevel() != "max" {
		t.Fatalf("ThinkingLevel = %q, want %q (must not bounce back to stale snapshot)", updated.GetThinkingLevel(), "max")
	}
	cmdRaw, err := os.ReadFile(siblingControlFile(ctrlPath, ".cmd.jsonl"))
	if err != nil || !strings.Contains(string(cmdRaw), `"set_thinking_level"`) || !strings.Contains(string(cmdRaw), `"max"`) {
		t.Fatalf("expected set_thinking_level command written to .cmd.jsonl, got err=%v raw=%q", err, string(cmdRaw))
	}
}

func TestGetSessionConfigTmuxAntigravityIncludesQuotaAndTranscriptSnapshot(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("HOME", tmp)
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	stateDir := filepath.Join(tmp, "state")
	convID := "conv-agy-tmux-1"
	logDir := filepath.Join(tmp, ".gemini", "antigravity-cli", "brain", convID, ".system_generated", "logs")
	if err := os.MkdirAll(logDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(
		filepath.Join(logDir, "transcript.jsonl"),
		[]byte(`{"type":"PLANNER_RESPONSE","step_index":1,"model":"gemini-4-neon-xhigh","input_tokens":50000,"output_tokens":1200,"cache_read_tokens":200000}`+"\n"),
		0o600,
	); err != nil {
		t.Fatal(err)
	}

	sessionID, err := sid.SID("antigravity", ws, "")
	if err != nil {
		t.Fatal(err)
	}
	if err := state.Save(stateDir, state.Record{
		Key:          sessionID,
		Tool:         "antigravity",
		Cwd:          ws,
		Conversation: &state.Conversation{ID: convID, Provider: "antigravity"},
	}); err != nil {
		t.Fatal(err)
	}

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"antigravity"}
	cfg.StateDir = stateDir
	cfg.AuditLog = filepath.Join(tmp, "audit.jsonl")
	svc, err := NewService(cfg)
	if err != nil {
		t.Fatal(err)
	}
	defer svc.Close()
	svc.Runtime = runtime.NewManager(filepath.Join(tmp, "rt-state"), nil)
	svc.Runtime.RecordQuota("antigravity", &sidekickv1.QuotaInfo{
		Windows: []*sidekickv1.QuotaWindow{{Label: "Gemini 5h", UsedPercent: 86, WindowMinutes: 300}},
	})
	svc.Tmux = &fakeMux{
		sessions: map[string]mux.Session{
			sessionID: {ID: sessionID, Tool: "antigravity", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
	}
	svc.Zellij = nil

	got, err := svc.GetSessionConfig(context.Background(), sessionID)
	if err != nil {
		t.Fatalf("GetSessionConfig: %v", err)
	}
	if got.GetModel() != "gemini-4-neon" || got.GetThinkingLevel() != "xhigh" {
		t.Fatalf("expected model=gemini-4-neon thinking=xhigh, got model=%q thinking=%q", got.GetModel(), got.GetThinkingLevel())
	}
	if got.GetContextUsage() == nil || got.GetContextUsage().GetUsedTokens() != 250000 || got.GetContextUsage().GetPercent() != 25 {
		t.Fatalf("unexpected ContextUsage: %+v", got.GetContextUsage())
	}
	if got.GetQuota() == nil || len(got.GetQuota().GetWindows()) == 0 || got.GetQuota().GetWindows()[0].GetUsedPercent() != 86 {
		t.Fatalf("expected recorded Antigravity quota attached, got %+v", got.GetQuota())
	}
}

func TestRPCTraceWindowTracksFramesWithoutCountingUserTextAsOutput(t *testing.T) {
	var window rpcTraceWindow
	text := &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "sensitive"}}}
	tool := &sidekickv1.Part{Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{CallId: "t"}}}
	window.observe(&sidekickv1.Message{Seq: 501, Role: sidekickv1.Role_ROLE_USER, Parts: []*sidekickv1.Part{text}})
	window.observe(&sidekickv1.Message{Seq: 503, Role: sidekickv1.Role_ROLE_ASSISTANT, Parts: []*sidekickv1.Part{text, tool}})
	window.observe(&sidekickv1.Message{Seq: 502, Role: sidekickv1.Role_ROLE_ASSISTANT, Parts: []*sidekickv1.Part{tool}})
	if window.high != 503 || window.users != 1 || window.texts != 1 || window.tools != 2 {
		t.Fatalf("unexpected counters: %+v", window)
	}
	window.flush("peer", "session", "idle")
	if window != (rpcTraceWindow{}) {
		t.Fatalf("stale counts: %+v", window)
	}
}
