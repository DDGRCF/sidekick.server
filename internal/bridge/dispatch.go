package bridge

import (
	"container/list"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// frameDispatcher serializes frames that share an ordering key while letting
// unrelated frames run concurrently. The Noise read loop invokes handlers
// synchronously in decrypt order, so enqueue order per key always matches the
// phone's send order; replies are correlated by reply_to and may complete in
// any order.
//
// Without this, one slow RPC (StartSession/resume, history scan) blocks every
// other request on the same phone connection because the read loop cannot
// proceed to the next frame — the phone then surfaces random RPC timeouts and
// the user's retry risks executing the operation twice.
type frameDispatcher struct {
	mu     sync.Mutex
	queues map[string]*keyQueue
}

type keyQueue struct {
	jobs   *list.List // of func()
	active bool
}

func newFrameDispatcher() *frameDispatcher {
	return &frameDispatcher{queues: make(map[string]*keyQueue)}
}

// Dispatch runs job. Empty key jobs run fully concurrently; non-empty key jobs
// run FIFO with respect to other jobs carrying the same key.
func (d *frameDispatcher) Dispatch(key string, job func()) {
	if key == "" {
		go job()
		return
	}
	d.mu.Lock()
	q := d.queues[key]
	if q == nil {
		q = &keyQueue{jobs: list.New()}
		d.queues[key] = q
	}
	q.jobs.PushBack(job)
	if !q.active {
		q.active = true
		go d.drain(key, q)
	}
	d.mu.Unlock()
}

func (d *frameDispatcher) drain(key string, q *keyQueue) {
	for {
		d.mu.Lock()
		if q.jobs.Len() == 0 {
			// Deleting while holding mu is race-free: a concurrent Dispatch
			// either sees the queue before deletion (and appends to it, but
			// then it would have observed active=true and not spawned a second
			// drainer — impossible here because we only reach this point when
			// the queue is empty and about to become inactive) or creates a
			// fresh queue after deletion. Jobs are never lost because the
			// delete only happens when the list is empty.
			q.active = false
			delete(d.queues, key)
			d.mu.Unlock()
			return
		}
		job := q.jobs.Remove(q.jobs.Front()).(func())
		d.mu.Unlock()
		job()
	}
}

// frameOrderKey classifies a client request frame for ordered dispatch.
// Frames that mutate or depend on one session's state serialize per session;
// StartSession serializes per (tool, cwd, resume target) so double-tapping
// resume cannot race two launches of the same conversation while independent
// starts still proceed in parallel. Read-only or self-correlated requests
// (offset-based media chunks, history/list queries) need no ordering.
func frameOrderKey(f *sidekickv1.Frame) string {
	const sep = "\x00"
	switch body := f.Body.(type) {
	case *sidekickv1.Frame_Input:
		return "sess" + sep + body.Input.GetSessionId()
	case *sidekickv1.Frame_Keys:
		return "sess" + sep + body.Keys.GetSessionId()
	case *sidekickv1.Frame_Subscribe:
		return "sess" + sep + body.Subscribe.GetSessionId()
	case *sidekickv1.Frame_Unsubscribe:
		return "sess" + sep + body.Unsubscribe.GetSessionId()
	case *sidekickv1.Frame_SetSessionConfig:
		return "sess" + sep + body.SetSessionConfig.GetSessionId()
	case *sidekickv1.Frame_SetAgentDefault, *sidekickv1.Frame_ClearAgentDefault:
		// Mutations for one tool are serialized so two rapid taps cannot reorder on disk.
		tool := ""
		if body := f.GetSetAgentDefault(); body != nil {
			tool = body.GetTool()
		} else if body := f.GetClearAgentDefault(); body != nil {
			tool = body.GetTool()
		}
		return "agent-default" + sep + strings.TrimSpace(tool)
	case *sidekickv1.Frame_Presence:
		return "sess" + sep + body.Presence.GetSessionId()
	case *sidekickv1.Frame_HandoverSession:
		return "sess" + sep + body.HandoverSession.GetSourceSessionId()
	case *sidekickv1.Frame_CompactSession:
		return "sess" + sep + body.CompactSession.GetSessionId()
	case *sidekickv1.Frame_PtyWrite:
		return "sess" + sep + body.PtyWrite.GetSessionId()
	case *sidekickv1.Frame_PtyResize:
		return "sess" + sep + body.PtyResize.GetSessionId()
	case *sidekickv1.Frame_SwitchToTerminal:
		return "sess" + sep + body.SwitchToTerminal.GetSessionId()
	// Frame_StopSession and Frame_InterruptTurn are intentionally unordered (empty key):
	// stopping a wedged session or aborting an active turn is an emergency control signal
	// and must preempt queued per-session RPCs rather than blocking behind a stuck call.
	// Frame_BtwQuery is intentionally left unordered (empty key): /btw is a read-only
	// out-of-band side question and must run concurrently with active turns, approvals, or inputs.
	case *sidekickv1.Frame_StartSession:
		req := body.StartSession
		return "start" + sep + req.GetTool() + sep + req.GetCwd() + sep + req.GetResumeConversationId()
	case *sidekickv1.Frame_UploadMedia:
		// Chunk writes carry explicit offsets, but eof triggers hash verification
		// and finalization, so chunks of one upload must apply in send order.
		return "upload" + sep + strings.TrimSpace(body.UploadMedia.GetUploadId())
	default:
		return ""
	}
}
