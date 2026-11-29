package bridge

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/config"
)

func TestOpRegistrySharesInflightExecution(t *testing.T) {
	r := newOpRegistry()
	var calls atomic.Int32
	release := make(chan struct{})
	fn := func(context.Context) (any, error) {
		calls.Add(1)
		<-release
		return "result", nil
	}

	const waiters = 8
	results := make(chan any, waiters)
	errs := make(chan error, waiters)
	for i := 0; i < waiters; i++ {
		go func() {
			res, err := r.do(context.Background(), "k", time.Minute, fn)
			if err != nil {
				errs <- err
				return
			}
			results <- res
		}()
	}
	// Let all callers arrive while the first execution is blocked.
	time.Sleep(50 * time.Millisecond)
	close(release)

	for i := 0; i < waiters; i++ {
		select {
		case res := <-results:
			if res != "result" {
				t.Fatalf("unexpected result %v", res)
			}
		case err := <-errs:
			t.Fatalf("unexpected error: %v", err)
		case <-time.After(2 * time.Second):
			t.Fatal("waiter never completed")
		}
	}
	if got := calls.Load(); got != 1 {
		t.Fatalf("expected exactly one execution, got %d", got)
	}
}

func TestOpRegistryCachesSuccessWithinTTL(t *testing.T) {
	r := newOpRegistry()
	var calls atomic.Int32
	fn := func(context.Context) (any, error) {
		calls.Add(1)
		return calls.Load(), nil
	}
	res1, err := r.do(context.Background(), "k", time.Minute, fn)
	if err != nil {
		t.Fatal(err)
	}
	res2, err := r.do(context.Background(), "k", time.Minute, fn)
	if err != nil {
		t.Fatal(err)
	}
	if res1 != res2 {
		t.Fatalf("expected replayed result, got %v then %v", res1, res2)
	}
	if calls.Load() != 1 {
		t.Fatalf("expected one execution, got %d", calls.Load())
	}
}

func TestOpRegistryDoesNotCacheFailures(t *testing.T) {
	r := newOpRegistry()
	var calls atomic.Int32
	fail := errors.New("boom")
	fn := func(context.Context) (any, error) {
		if calls.Add(1) == 1 {
			return nil, fail
		}
		return "recovered", nil
	}
	if _, err := r.do(context.Background(), "k", time.Minute, fn); !errors.Is(err, fail) {
		t.Fatalf("expected failure, got %v", err)
	}
	res, err := r.do(context.Background(), "k", time.Minute, fn)
	if err != nil {
		t.Fatal(err)
	}
	if res != "recovered" {
		t.Fatalf("expected re-execution after failure, got %v", res)
	}
	if calls.Load() != 2 {
		t.Fatalf("expected two executions, got %d", calls.Load())
	}
}

func TestOpRegistryZeroTTLDisablesCaching(t *testing.T) {
	r := newOpRegistry()
	var calls atomic.Int32
	fn := func(context.Context) (any, error) {
		calls.Add(1)
		return nil, nil
	}
	_, _ = r.do(context.Background(), "k", 0, fn)
	_, _ = r.do(context.Background(), "k", 0, fn)
	if calls.Load() != 2 {
		t.Fatalf("expected no caching with ttl=0, got %d executions", calls.Load())
	}
}

func TestOpRegistryInvalidateSession(t *testing.T) {
	r := newOpRegistry()
	var calls atomic.Int32
	fn := func(context.Context) (any, error) {
		calls.Add(1)
		return &sessionResultHolder{id: "sess-1", value: "v"}, nil
	}
	if _, err := r.do(context.Background(), "k", time.Minute, fn); err != nil {
		t.Fatal(err)
	}
	r.invalidateSession("sess-1")
	if _, err := r.do(context.Background(), "k", time.Minute, fn); err != nil {
		t.Fatal(err)
	}
	if calls.Load() != 2 {
		t.Fatalf("expected re-execution after invalidation, got %d executions", calls.Load())
	}
}

func TestOpRegistryWaiterContextCancel(t *testing.T) {
	r := newOpRegistry()
	release := make(chan struct{})
	defer close(release)
	fn := func(context.Context) (any, error) {
		<-release
		return nil, nil
	}
	go func() {
		_, _ = r.do(context.Background(), "k", time.Minute, fn)
	}()
	time.Sleep(20 * time.Millisecond)

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		_, err := r.do(ctx, "k", time.Minute, fn)
		done <- err
	}()
	time.Sleep(20 * time.Millisecond)
	cancel()
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("expected context.Canceled, got %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("waiter did not respect context cancellation")
	}
}

func TestStartSessionDedupeLaunchesSingleAgent(t *testing.T) {
	// Two concurrent StartSession calls for the same resume target must share
	// one execution — before the operation registry, both could pass the
	// runtime's not-yet-registered check and spawn duplicate agents.
	slowScript := `
import json, sys, time

time.sleep(1.5)
for line in sys.stdin:
    msg = json.loads(line)
    t = msg.get("type")
    if t == "get_available_thinking_levels":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"levels":["off"]}}), flush=True)
    elif t == "get_available_models":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"models":[]}}), flush=True)
    elif t == "get_state":
        print(json.dumps({"id":msg["id"],"type":"response","command":t,"success":True,"data":{"model":{},"thinkingLevel":"off","isStreaming":False,"sessionId":"dedup-1"}}), flush=True)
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
	var spawns atomic.Int32
	svc.Runtime.WithCommandFactory(func(ctx context.Context, _, cwd string, _ []string, extraEnv map[string]string) (*exec.Cmd, error) {
		spawns.Add(1)
		cmd := exec.CommandContext(ctx, exe, "-test.run=^TestHelperBridgeAgentProcess$")
		cmd.Dir = cwd
		env := append(os.Environ(), "GO_WANT_BRIDGE_AGENT=1", "SIDEKICK_BRIDGE_SCRIPT="+slowScript)
		for k, v := range extraEnv {
			env = append(env, k+"="+v)
		}
		cmd.Env = env
		return cmd, nil
	})

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()

	const callers = 3
	type outcome struct {
		id  string
		err error
	}
	out := make(chan outcome, callers)
	var wg sync.WaitGroup
	for i := 0; i < callers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			sess, err := svc.StartSession(ctx, "phone-1", "pi", ws, "", "")
			if err != nil {
				out <- outcome{err: err}
				return
			}
			out <- outcome{id: sess.GetId()}
		}()
	}
	wg.Wait()
	close(out)

	var firstID string
	count := 0
	for o := range out {
		if o.err != nil {
			t.Fatalf("start failed: %v", o.err)
		}
		count++
		if firstID == "" {
			firstID = o.id
		} else if o.id != firstID {
			t.Fatalf("concurrent starts returned different sessions: %q vs %q", firstID, o.id)
		}
	}
	if count != callers {
		t.Fatalf("expected %d outcomes, got %d", callers, count)
	}
	if got := spawns.Load(); got != 1 {
		t.Fatalf("expected exactly one agent process, got %d", got)
	}
	// A sequential second start of a NEW session must still launch a second agent:
	// in-flight sharing does not outlive completion for non-resume starts.
	if _, err := svc.StartSession(ctx, "phone-1", "pi", ws, "", ""); err != nil {
		t.Fatal(err)
	}
	if got := spawns.Load(); got != 2 {
		t.Fatalf("expected a second agent for the sequential new start, got %d", got)
	}
}
