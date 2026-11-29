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
