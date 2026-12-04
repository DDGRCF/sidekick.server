package bridge

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

// A hidden duplicate session used to resolve differently for subscribe (deduped
// list: session missing, stream never binds) and for input (raw list: redirected
// to the owner). The phone then typed into one session and saw the reply on
// another. Both paths now go through ResolveStreamTarget.
func TestResolveStreamTargetFollowsConversationOwner(t *testing.T) {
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
	svc.Tmux = &fakeMux{sessions: map[string]mux.Session{owner.ID: owner, dup.ID: dup}}
	svc.Zellij = nil

	for _, it := range []struct{ id, iid string }{{owner.ID, "11111111"}, {dup.ID, "22222222"}} {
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

	ctx := context.Background()

	canonical, convID, source := svc.ResolveStreamTarget(ctx, dup.ID)
	if canonical != owner.ID {
		t.Fatalf("stream target for hidden duplicate = %q, want owner %q", canonical, owner.ID)
	}
	if convID != "conv-x" {
		t.Fatalf("conv = %q, want conv-x", convID)
	}
	if source != "dedupe-owner" {
		t.Fatalf("binding source = %q, want dedupe-owner", source)
	}

	canonical, convID, source = svc.ResolveStreamTarget(ctx, owner.ID)
	if canonical != owner.ID || convID != "conv-x" || source != "session-record" {
		t.Fatalf("owner target = (%q, %q, %q), want (%q, conv-x, session-record)", canonical, convID, source, owner.ID)
	}

	// Unknown sessions must not be rewritten into something else.
	canonical, _, source = svc.ResolveStreamTarget(ctx, "devin nope 00000000")
	if canonical != "devin nope 00000000" || source != "unknown-session" {
		t.Fatalf("unknown session target = (%q, %q), want unchanged/unknown-session", canonical, source)
	}
}

// Input must report where the text actually went so callers can follow the
// write instead of the addressed session.
func TestInputToReportsRedirectedSession(t *testing.T) {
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
	svc.Tmux = &fakeMux{sessions: map[string]mux.Session{owner.ID: owner, dup.ID: dup}}
	svc.Zellij = nil

	for _, it := range []struct{ id, iid string }{{owner.ID, "11111111"}, {dup.ID, "22222222"}} {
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

	actual, err := svc.InputTo(context.Background(), "dev-1", dup.ID, "hello", true)
	if err != nil {
		t.Fatalf("InputTo: %v", err)
	}
	if actual != owner.ID {
		t.Fatalf("InputTo reported %q, want owner %q", actual, owner.ID)
	}
}

// announceChatIdentity performs the Hello handshake a real phone does. The
// bridge refuses to stream to a peer that has not announced chatIdentityCap, so
// a test that subscribes without it would be testing the refusal, not the stream.
func announceChatIdentity(ctx context.Context, t *testing.T, rh *RemoteHandler, peer string) {
	t.Helper()
	// processFrame, not HandleFrame: a real phone waits for the Hello reply before
	// subscribing, while HandleFrame dispatches concurrently and the Subscribe
	// could be evaluated before the capability is recorded.
	rh.processFrame(ctx, peer, &sidekickv1.Frame{
		Id: 9000,
		Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{
			Agent:        "phone-test",
			Capabilities: []string{chatIdentityCap},
		}},
	})
}
