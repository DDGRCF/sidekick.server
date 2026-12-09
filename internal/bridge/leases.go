package bridge

import (
	"context"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

// conversationOwner names the one live session that currently owns a provider
// conversation, regardless of which backend hosts it.
type conversationOwner struct {
	Session *sidekickv1.Session
	// Backend distinguishes how the ownership is hosted: BACKEND_RPC means the
	// bridge's own runtime manager drives the conversation natively; a mux
	// backend means a terminal multiplexer window (usually driven by the local
	// nvim instance) has it open.
	Backend sidekickv1.Backend
}

// findConversationOwner resolves the single live owner of (tool, convID) across
// every backend the bridge can observe.
//
// This is deliberately a live derived lookup rather than a stored lease table
// with expiry/renewal: ownership here is ground truth re-scanned at decision
// time, so it can never go stale the way a lease cache would (a stored lease
// outliving its owner is exactly how duplicate-resume bugs reappear). The cost
// is one mux session scan per resume — cheap at user-action rates.
//
// Mux sessions are matched only through authoritative state metadata written by
// the local nvim instance — never through recency guesses, which are precisely
// what used to cross-wire phone views into foreign conversations. A mux session
// whose nvim never persisted conversation metadata is invisible here; that is a
// known limitation of terminal-scraped agents, not a license to guess.
func (s *Service) findConversationOwner(ctx context.Context, tool, convID string) *conversationOwner {
	if convID == "" {
		return nil
	}
	canonical := runtime.CanonicalTool(tool)

	// Native RPC sessions are the strongest owners: the agent process itself
	// reported the conversation id during handshake.
	if s.Runtime != nil {
		if rt := s.Runtime.FindByConversation(canonical, convID); rt != nil {
			if ps := rt.ProtoSession(); ps != nil {
				chatTrace("owner.rpc", "tool", canonical, "conv", shortID(convID), "sid", ps.GetId(), "live", ps.GetLive())
				return &conversationOwner{Session: ps, Backend: sidekickv1.Backend_BACKEND_RPC}
			}
		}
	}

	// Mux sessions via their nvim-persisted conversation binding.
	recs, _ := state.List(s.StateDir)
	convSid := make(map[string]string) // sid -> conv id, canonical tool only
	for _, r := range recs {
		if r.Conversation == nil || r.Conversation.ID == "" {
			continue
		}
		if canonical != "" && runtime.CanonicalTool(r.Tool) != canonical {
			continue
		}
		convSid[r.Key] = r.Conversation.ID
	}
	if len(convSid) == 0 {
		return nil
	}
	for _, b := range s.backends() {
		sessions, err := b.List(ctx)
		if err != nil {
			continue
		}
		for i := range sessions {
			ms := sessions[i]
			if convSid[ms.ID] != convID {
				continue
			}
			if ms.Dead {
				// The mux session outlived its agent (remain-on-exit, or a pane that
				// dropped back to a shell). Returning it would attach the phone to an
				// empty terminal instead of resuming the conversation.
				chatTraceWarn("owner.skip-dead-pane", "tool", canonical, "conv", shortID(convID),
					"sid", ms.ID, "backend", ms.Backend.String())
				continue
			}
			ps := &sidekickv1.Session{
				Id:                 ms.ID,
				Tool:               ms.Tool,
				InstanceId:         ms.InstanceID,
				Backend:            ms.Backend,
				Live:               true,
				AttachedLocally:    ms.AttachedLocally,
				LastActivityUnixMs: ms.LastActivityUnixMs,
				Conversation: &sidekickv1.Conversation{
					Id:        convID,
					Provider:  canonical,
					Resumable: true,
				},
			}
			// Prefer cwd/title from the state record when present.
			for _, r := range recs {
				if r.Key == ms.ID {
					ps.Cwd = r.Cwd
					ps.Title = r.Title
					break
				}
			}
			chatTrace("owner.mux", "tool", canonical, "conv", shortID(convID), "sid", ms.ID, "backend", ms.Backend.String())
			return &conversationOwner{Session: ps, Backend: ms.Backend}
		}
	}
	return nil
}
