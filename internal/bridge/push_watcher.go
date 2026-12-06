package bridge

import (
	"context"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

// PushNotifyFunc emits a coarse, transcript-free offline wake-up hint through
// the relay channel when a live agent session needs attention or completes a turn.
type PushNotifyFunc func(ctx context.Context, kind, sessionID, tool string) error

type watchedSessionState struct {
	running  bool
	activity sidekickv1.SessionActivity
	reqIDs   map[string]struct{}
	tool     string
}

// PushWatcher monitors native RPC sessions on the bridge so offline phones can
// still receive wake-up notifications even when no phone holds an active WSS
// subscription to the bridge.
type PushWatcher struct {
	Mgr          *runtime.Manager
	ListSessions func() []runtime.Session
	Notify       PushNotifyFunc
	Interval     time.Duration

	mu     sync.Mutex
	states map[string]*watchedSessionState
}

// NewPushWatcher constructs a PushWatcher polling mgr every 2 seconds.
func NewPushWatcher(mgr *runtime.Manager, notify PushNotifyFunc) *PushWatcher {
	return &PushWatcher{
		Mgr:      mgr,
		Notify:   notify,
		Interval: 2 * time.Second,
		states:   make(map[string]*watchedSessionState),
	}
}

// Run polls until ctx is cancelled.
func (w *PushWatcher) Run(ctx context.Context) {
	if w == nil || (w.Mgr == nil && w.ListSessions == nil) || w.Notify == nil {
		return
	}
	interval := w.Interval
	if interval <= 0 {
		interval = 2 * time.Second
	}
	w.PollOnce(ctx)
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			w.PollOnce(ctx)
		}
	}
}

// PollOnce inspects all active runtime sessions and emits push hints for newly
// arrived approvals/questions, turn completions, and session errors.
func (w *PushWatcher) PollOnce(ctx context.Context) {
	if w == nil || w.Notify == nil {
		return
	}
	var sessions []runtime.Session
	if w.ListSessions != nil {
		sessions = w.ListSessions()
	} else if w.Mgr != nil {
		sessions = w.Mgr.Sessions()
	} else {
		return
	}
	type emission struct {
		kind string
		sid  string
		tool string
	}
	var emits []emission

	w.mu.Lock()
	if w.states == nil {
		w.states = make(map[string]*watchedSessionState)
	}
	alive := make(map[string]struct{}, len(sessions))
	for _, sess := range sessions {
		sid := sess.ID()
		alive[sid] = struct{}{}
		protoSess := sess.ProtoSession()
		cfg := sess.Config()
		reqs := sess.PendingRequests()

		tool := sess.Tool()
		activity := sidekickv1.SessionActivity_SESSION_ACTIVITY_UNSPECIFIED
		if protoSess != nil {
			activity = protoSess.GetActivity()
			if protoSess.GetTool() != "" {
				tool = protoSess.GetTool()
			}
		}
		running := (cfg != nil && cfg.GetIsRunning()) || activity == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING

		curReqs := make(map[string]struct{}, len(reqs))
		prev, existed := w.states[sid]
		for _, r := range reqs {
			if r == nil || r.GetResolved() || r.GetRequestId() == "" {
				continue
			}
			curReqs[r.GetRequestId()] = struct{}{}
			if existed {
				if _, seen := prev.reqIDs[r.GetRequestId()]; !seen {
					kind := "approval"
					if r.GetKind() == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT {
						kind = "question"
					}
					emits = append(emits, emission{kind: kind, sid: sid, tool: tool})
				}
			}
		}

		if existed {
			if prev.running && !running && len(curReqs) == 0 && activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_ERROR {
				emits = append(emits, emission{kind: "turn_completed", sid: sid, tool: tool})
			}
			if prev.activity != sidekickv1.SessionActivity_SESSION_ACTIVITY_ERROR && activity == sidekickv1.SessionActivity_SESSION_ACTIVITY_ERROR {
				emits = append(emits, emission{kind: "error", sid: sid, tool: tool})
			}
		}

		w.states[sid] = &watchedSessionState{
			running:  running,
			activity: activity,
			reqIDs:   curReqs,
			tool:     tool,
		}
	}
	for sid := range w.states {
		if _, ok := alive[sid]; !ok {
			delete(w.states, sid)
		}
	}
	w.mu.Unlock()

	for _, e := range emits {
		_ = w.Notify(ctx, e.kind, e.sid, e.tool)
	}
}
