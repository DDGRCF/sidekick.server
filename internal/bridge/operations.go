package bridge

import (
	"context"
	"sync"
	"time"
)

// opRegistry dedupes execution of mutating operations by a semantic key
// derived from the request itself (resume conversation id, target session id,
// handover source). Semantic keys are strictly stronger than client-generated
// operation ids because they protect every client — including ones that retry
// after a tunnel reconnect with no memory of the first attempt.
//
// Two protections are layered here:
//
//  1. In-flight sharing: while the first execution is still running, duplicate
//     requests attach to it and receive the same outcome instead of starting a
//     second agent/nvim window/mux session. This closes the hole where the
//     runtime-level conversation dedupe cannot help because the session is not
//     registered yet — the exact race that produced duplicate zellij windows.
//  2. Success caching (optional, ttl > 0): a retry that arrives shortly after
//     the first execution completed — typically because the reply was lost to
//     a tunnel drop — replays the recorded result instead of re-executing.
//     Failures are never cached, so a retry after a genuine error re-executes,
//     which is the correct semantics for an operation that did not happen.
//
// Cached successes are invalidated when the session they reference is stopped.
type opRegistry struct {
	mu  sync.Mutex
	ops map[string]*opEntry
}

type opEntry struct {
	done      chan struct{} // closed when the first execution finishes
	result    any           // typed per operation kind (callers type-assert)
	err       error
	expiresAt time.Time // zero while in-flight
}

func newOpRegistry() *opRegistry {
	return &opRegistry{ops: make(map[string]*opEntry)}
}

// do executes fn at most once per key within the cache window. Callers
// arriving while the first execution is in-flight wait for it (or until their
// own ctx ends) and share its outcome.
func (r *opRegistry) do(ctx context.Context, key string, ttl time.Duration, fn func(context.Context) (any, error)) (any, error) {
	r.mu.Lock()
	now := time.Now()
	if e, ok := r.ops[key]; ok {
		if e.expiresAt.IsZero() {
			done := e.done
			r.mu.Unlock()
			select {
			case <-done:
				r.mu.Lock()
				defer r.mu.Unlock()
				return e.result, e.err
			case <-ctx.Done():
				return nil, ctx.Err()
			}
		}
		if now.Before(e.expiresAt) {
			res := e.result
			r.mu.Unlock()
			return res, nil
		}
		delete(r.ops, key)
	}
	e := &opEntry{done: make(chan struct{})}
	r.ops[key] = e
	r.evictLocked(now)
	r.mu.Unlock()

	res, err := fn(ctx)

	r.mu.Lock()
	e.result = res
	e.err = err
	close(e.done)
	if err != nil || ttl <= 0 {
		// Failures re-execute on retry; in-flight-only operations are forgotten
		// as soon as they complete. Waiters already hold the entry pointer, so
		// deletion here does not lose their results.
		delete(r.ops, key)
	} else {
		e.expiresAt = time.Now().Add(ttl)
	}
	r.mu.Unlock()
	return res, err
}

// invalidateSession drops every cached success whose result is a Session with
// the given id, so stopping a session and re-resuming it never replays a dead
// session descriptor.
func (r *opRegistry) invalidateSession(sessionID string) {
	if sessionID == "" {
		return
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	for k, e := range r.ops {
		if e.expiresAt.IsZero() {
			continue
		}
		if sess, ok := e.result.(*sessionResultHolder); ok && sess.id == sessionID {
			delete(r.ops, k)
		}
	}
}

// sessionResultHolder wraps cached results that reference a session id so
// invalidateSession can find them without type-switching on every op kind.
type sessionResultHolder struct {
	id    string
	value any
}

func (r *opRegistry) evictLocked(now time.Time) {
	for k, e := range r.ops {
		if !e.expiresAt.IsZero() && !now.Before(e.expiresAt) {
			delete(r.ops, k)
		}
	}
}
