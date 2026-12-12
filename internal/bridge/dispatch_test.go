package bridge

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
)

func TestDispatcherPreservesPerKeyOrder(t *testing.T) {
	d := newFrameDispatcher()
	const keys = 4
	const perKey = 50

	var mu sync.Mutex
	executed := make(map[string][]int)

	// Each key has exactly one producer enqueueing in ascending order — matching
	// the real read loop, which is the single ordered producer per Noise stream.
	// Different keys are produced concurrently.
	var wg sync.WaitGroup
	for k := 0; k < keys; k++ {
		key := fmt.Sprintf("key-%d", k)
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := 0; i < perKey; i++ {
				i := i
				d.Dispatch(key, func() {
					mu.Lock()
					executed[key] = append(executed[key], i)
					mu.Unlock()
				})
			}
		}()
	}
	wg.Wait()

	// All jobs must eventually run; drain happens asynchronously.
	deadline := time.Now().Add(5 * time.Second)
	for {
		mu.Lock()
		done := true
		for k := 0; k < keys; k++ {
			if len(executed[fmt.Sprintf("key-%d", k)]) != perKey {
				done = false
			}
		}
		mu.Unlock()
		if done {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for jobs")
		}
		time.Sleep(time.Millisecond)
	}

	mu.Lock()
	defer mu.Unlock()
	for key, order := range executed {
		for i, v := range order {
			if v != i {
				t.Fatalf("%s executed out of order: %v", key, order)
			}
		}
	}
}

func TestDispatcherSlowKeyDoesNotBlockOthers(t *testing.T) {
	d := newFrameDispatcher()

	release := make(chan struct{})
	slowStarted := make(chan struct{})
	d.Dispatch("slow-key", func() {
		close(slowStarted)
		<-release
	})

	<-slowStarted
	// While the slow key is blocked, other keyed and unkeyed jobs must still run.
	done := make(chan string, 4)
	d.Dispatch("slow-key", func() { done <- "slow-second" })
	d.Dispatch("other-key", func() { done <- "other-key" })
	d.Dispatch("", func() { done <- "unkeyed" })

	got := make(map[string]bool)
	timer := time.After(2 * time.Second)
	for len(got) < 2 {
		select {
		case v := <-done:
			got[v] = true
		case <-timer:
			t.Fatalf("timed out; completed: %v", got)
		}
	}
	if !got["other-key"] || !got["unkeyed"] {
		t.Fatalf("unexpected completions: %v", got)
	}

	// The second slow-key job must still be queued behind the first.
	select {
	case v := <-done:
		t.Fatalf("slow-key second job overtook the blocked first job: %s", v)
	case <-time.After(50 * time.Millisecond):
	}

	close(release)
	timer2 := time.After(2 * time.Second)
	for len(got) < 3 {
		select {
		case v := <-done:
			got[v] = true
		case <-timer2:
			t.Fatalf("timed out after release; completed: %v", got)
		}
	}
	if !got["slow-second"] {
		t.Fatalf("slow second job never ran: %v", got)
	}
}

func TestDispatcherQueueCleanup(t *testing.T) {
	d := newFrameDispatcher()
	done := make(chan struct{})
	d.Dispatch("ephemeral", func() { close(done) })
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("job never ran")
	}
	deadline := time.Now().Add(2 * time.Second)
	for {
		d.mu.Lock()
		n := len(d.queues)
		d.mu.Unlock()
		if n == 0 {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("queue entry leaked: %d queues remain", n)
		}
		time.Sleep(time.Millisecond)
	}
}

func TestFrameOrderKey(t *testing.T) {
	cases := []struct {
		name  string
		frame *sidekickv1.Frame
		want  string
	}{
		{
			name:  "input keyed by session",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_Input{Input: &sidekickv1.InputRequest{SessionId: "s1"}}},
			want:  "sess\x00s1",
		},
		{
			name:  "keys same key as input",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_Keys{Keys: &sidekickv1.KeysRequest{SessionId: "s1"}}},
			want:  "sess\x00s1",
		},
		{
			name:  "subscribe same key",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_Subscribe{Subscribe: &sidekickv1.SubscribeRequest{SessionId: "s1"}}},
			want:  "sess\x00s1",
		},
		{
			name: "start keyed by target tuple",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_StartSession{StartSession: &sidekickv1.StartSessionRequest{
				Tool: "devin", Cwd: "/ws", ResumeConversationId: "conv-1",
			}}},
			want: "start\x00devin\x00/ws\x00conv-1",
		},
		{
			name: "start without resume differs",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_StartSession{StartSession: &sidekickv1.StartSessionRequest{
				Tool: "devin", Cwd: "/ws",
			}}},
			want: "start\x00devin\x00/ws\x00",
		},
		{
			name:  "upload keyed by upload id",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_UploadMedia{UploadMedia: &sidekickv1.UploadMediaRequest{UploadId: "u1"}}},
			want:  "upload\x00u1",
		},
		{
			name: "set default keyed by tool",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_SetAgentDefault{SetAgentDefault: &sidekickv1.SetAgentDefaultRequest{
				Tool: "pi", Model: "m", ThinkingLevel: "high",
			}}},
			want: "agent-default\x00pi",
		},
		{
			name:  "clear default shares set lane",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_ClearAgentDefault{ClearAgentDefault: &sidekickv1.ClearAgentDefaultRequest{Tool: "pi"}}},
			want:  "agent-default\x00pi",
		},
		{
			name:  "hello unkeyed",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{}}},
			want:  "",
		},
		{
			name:  "list sessions unkeyed",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_ListSessions{ListSessions: &sidekickv1.ListSessionsRequest{}}},
			want:  "",
		},
		{
			name:  "get messages unkeyed",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_GetMessages{GetMessages: &sidekickv1.GetMessagesRequest{ConversationId: "c"}}},
			want:  "",
		},
		{
			name:  "stop session unkeyed to preempt wedged lane",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_StopSession{StopSession: &sidekickv1.StopSessionRequest{SessionId: "s1"}}},
			want:  "",
		},
		{
			name:  "interrupt turn unkeyed to preempt wedged lane",
			frame: &sidekickv1.Frame{Body: &sidekickv1.Frame_InterruptTurn{InterruptTurn: &sidekickv1.InterruptTurnRequest{SessionId: "s1"}}},
			want:  "",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := frameOrderKey(tc.frame); got != tc.want {
				t.Fatalf("frameOrderKey = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestRemoteHandlerSlowStartDoesNotBlockHello(t *testing.T) {
	// A StartSession whose runtime handshake hangs must not block unrelated
	// requests on the same phone connection: Hello is unkeyed and must be
	// answered while the start is still in flight. This is the regression test
	// for the synchronous read-loop dispatch that caused phone-side RPC
	// timeouts whenever any single operation was slow.
	// The fake agent never answers anything, so the runtime startup handshake
	// blocks inside StartSession for the whole test window.
	slowScript := `
import time
time.sleep(30)
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"pi"}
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
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+slowScript)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})

	sent := make(chan *sidekickv1.Frame, 16)
	rh := NewRemoteHandler(svc, "bridge-test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		sent <- f
		return nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	// Kick off the slow start; it must not complete within the test window.
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   1,
		Body: &sidekickv1.Frame_StartSession{StartSession: &sidekickv1.StartSessionRequest{Tool: "pi", Cwd: ws}},
	})
	// Immediately ask something unrelated; with synchronous dispatch this
	// would only be answered after the 30s start finishes.
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   2,
		Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{}},
	})

	timer := time.NewTimer(3 * time.Second)
	defer timer.Stop()
	for {
		select {
		case f := <-sent:
			if f.ReplyTo == 2 {
				if f.GetHello() == nil {
					t.Fatalf("expected hello reply, got %+v", f.Body)
				}
				// Join the cancelled startup before TempDir cleanup races its state writes.
				cancel()
				select {
				case stopped := <-sent:
					if stopped.ReplyTo != 1 {
						t.Fatalf("unexpected reply after cancellation: %v", stopped)
					}
				case <-time.After(5 * time.Second):
					t.Fatal("cancelled startup did not finish")
				}
				return
			}
			if f.ReplyTo == 1 {
				t.Fatal("slow start finished before hello reply; test premise broken")
			}
		case <-timer.C:
			t.Fatal("hello was blocked behind the slow StartSession")
		}
	}
}

func TestRemoteHandlerStopAndInterruptPreemptWedgedSessionLane(t *testing.T) {
	acpWedgedScript := `
import json, sys, os

ws = os.getcwd()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-wedge-1","models":{"currentModelId":"gemini-3-pro","availableModels":[]}}}), flush=True)
    elif m == "session/resume":
        print(json.dumps({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"acp-wedge-1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"}]}}}), flush=True)
    elif m == "session/set_model":
        # Intentionally hang without responding to wedge the per-session RPC lane.
        with open(os.path.join(ws, "set-model-entered"), "w") as f:
            f.write("yes")
    elif m == "session/cancel":
        assert "id" not in msg, f"session/cancel must be a notification, got id={msg.get('id')}"
        with open(os.path.join(ws, "cancel-notified"), "w") as f:
            f.write("yes")
`
	tmp := t.TempDir()
	ws := filepath.Join(tmp, "ws")
	_ = os.MkdirAll(ws, 0o755)
	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	cfg.Tools = []string{"antigravity"}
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
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+acpWedgedScript)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})

	sent := make(chan *sidekickv1.Frame, 32)
	var sendMu sync.Mutex
	rh := NewRemoteHandler(svc, "bridge-test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		sendMu.Lock()
		sent <- f
		sendMu.Unlock()
		return nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   1,
		Body: &sidekickv1.Frame_StartSession{StartSession: &sidekickv1.StartSessionRequest{Tool: "antigravity", Cwd: ws}},
	})

	replies := make(map[uint64]*sidekickv1.Frame)
	waitReply := func(id uint64) *sidekickv1.Frame {
		if f, ok := replies[id]; ok {
			delete(replies, id)
			return f
		}
		deadline := time.NewTimer(3 * time.Second)
		defer deadline.Stop()
		for {
			select {
			case f := <-sent:
				if f.ReplyTo == id {
					return f
				}
				if f.ReplyTo != 0 {
					replies[f.ReplyTo] = f
				}
			case <-deadline.C:
				t.Fatalf("timed out waiting for reply to frame id=%d", id)
			}
		}
	}

	started := waitReply(1)
	sidStr := started.GetSessionStarted().GetSession().GetId()
	if sidStr == "" {
		t.Fatalf("expected non-empty sid, got %+v", started.Body)
	}

	// Trigger a wedged SetSessionConfig that blocks inside session/set_model on the per-session lane.
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 2,
		Body: &sidekickv1.Frame_SetSessionConfig{
			SetSessionConfig: &sidekickv1.SetSessionConfigRequest{SessionId: sidStr, Model: "gemini-next"},
		},
	})

	enterDeadline := time.Now().Add(2 * time.Second)
	for {
		if _, err := os.Stat(filepath.Join(ws, "set-model-entered")); err == nil {
			break
		}
		if time.Now().After(enterDeadline) {
			t.Fatal("SetSessionConfig never reached session/set_model")
		}
		time.Sleep(10 * time.Millisecond)
	}

	// Both InterruptTurn and StopSession must preempt the wedged lane and succeed immediately.
	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   3,
		Body: &sidekickv1.Frame_InterruptTurn{InterruptTurn: &sidekickv1.InterruptTurnRequest{SessionId: sidStr}},
	})
	intReply := waitReply(3)
	if intReply.GetAck() == nil {
		t.Fatalf("expected Ack for InterruptTurn, got %+v", intReply.Body)
	}

	cancelDeadline := time.Now().Add(2 * time.Second)
	for {
		if _, err := os.Stat(filepath.Join(ws, "cancel-notified")); err == nil {
			break
		}
		if time.Now().After(cancelDeadline) {
			t.Fatal("agy subprocess never received session/cancel notification")
		}
		time.Sleep(10 * time.Millisecond)
	}

	rh.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id:   4,
		Body: &sidekickv1.Frame_StopSession{StopSession: &sidekickv1.StopSessionRequest{SessionId: sidStr}},
	})
	stopReply := waitReply(4)
	if stopReply.GetAck() == nil {
		t.Fatalf("expected Ack for StopSession, got %+v", stopReply.Body)
	}
	if svc.Runtime.Get(sidStr) != nil {
		t.Fatalf("session %q still present in Runtime after StopSession", sidStr)
	}
	// Closing the session must fail pending RPC calls so SetSessionConfig also unblocks cleanly.
	cfgReply := waitReply(2)
	if cfgReply.GetSessionConfig_() == nil {
		t.Fatalf("expected unblocked SetSessionConfig reply, got %+v", cfgReply.Body)
	}
}
