package bridge

import (
	"context"
	"sync/atomic"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/mux"
)

func TestLiveConvToSidSkipsClosedSessions(t *testing.T) {
	// A runtime session whose agent exited stays in the manager until the next
	// Start/Stop, reporting Live=false. Binding a history row to it makes the
	// phone open a dead chat instead of resuming the conversation.
	closed := &sidekickv1.Session{
		Id:           "pi dead",
		Tool:         "pi",
		Live:         false,
		Conversation: &sidekickv1.Conversation{Id: "conv-1", Provider: "pi"},
	}
	live := &sidekickv1.Session{
		Id:           "pi live",
		Tool:         "pi",
		Live:         true,
		Conversation: &sidekickv1.Conversation{Id: "conv-2", Provider: "pi"},
	}

	got := liveConvToSid([]*sidekickv1.Session{closed, live})
	if _, ok := got["pi:conv-1"]; ok {
		t.Fatalf("closed session must not be bound to a history row: %v", got)
	}
	if got["pi:conv-2"] != "pi live" {
		t.Fatalf("live session missing from binding: %v", got)
	}
}

func TestOwnerScorePrefersLiveSessionOverRecentClosedRpc(t *testing.T) {
	// ownerScore gives RPC a large structural bonus. Without a liveness term a
	// crashed RPC session outranks a healthy mux pane, and input/stream routing
	// (resolveInputTarget, ResolveStreamTarget) follows it into the dead one.
	nowMs := time.Now().UnixMilli()
	liveMux := &sidekickv1.Session{
		Id:                 "pi mux",
		Tool:               "pi",
		Backend:            sidekickv1.Backend_BACKEND_TMUX,
		Live:               true,
		LastActivityUnixMs: nowMs - 60_000,
	}
	closedRPC := &sidekickv1.Session{
		Id:                 "pi rpc",
		Tool:               "pi",
		Backend:            sidekickv1.Backend_BACKEND_RPC,
		Live:               false,
		LastActivityUnixMs: nowMs,
	}
	if ownerScore(liveMux) <= ownerScore(closedRPC) {
		t.Fatalf("live session must outrank a closed one: live=%d closed=%d",
			ownerScore(liveMux), ownerScore(closedRPC))
	}
}

func TestStartResumeDoesNotReplayClosedCachedSession(t *testing.T) {
	// Resume successes are cached for two minutes so a retry after a tunnel
	// drop cannot launch a duplicate agent. If the agent exits in between, the
	// replay hands the phone a dead session and the conversation never reopens.
	svc, hm, ws, _ := setupOwnerAttachEnv(t, "conv-1")
	defer svc.Close()
	hm.sessions = map[string]mux.Session{}
	var spawns atomic.Int32
	countSpawnsFactory(svc, &spawns, piOwnerScript)

	dead := &sidekickv1.Session{
		Id:           "pi dead",
		Tool:         "pi",
		Backend:      sidekickv1.Backend_BACKEND_RPC,
		Live:         false,
		Conversation: &sidekickv1.Conversation{Id: "conv-1", Provider: "pi"},
	}
	key := resumeOpKey("pi", ws, "conv-1", true, false)
	entry := &opEntry{
		done:      make(chan struct{}),
		result:    &sessionResultHolder{id: dead.GetId(), value: dead},
		expiresAt: time.Now().Add(time.Minute),
	}
	close(entry.done)
	svc.ops.mu.Lock()
	svc.ops.ops[key] = entry
	svc.ops.mu.Unlock()

	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	sess, err := svc.StartSession(ctx, "phone-1", "pi", ws, "conv-1", "", true)
	if err != nil {
		t.Fatal(err)
	}
	if sess.GetId() == dead.GetId() {
		t.Fatalf("replayed cached session %q whose agent had exited", dead.GetId())
	}
	if !sess.GetLive() {
		t.Fatalf("resumed session is not live: %+v", sess)
	}
	if got := spawns.Load(); got != 1 {
		t.Fatalf("expected exactly one fresh spawn after dropping the stale replay, got %d", got)
	}
}
