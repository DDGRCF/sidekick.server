package runtime

import (
	"context"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

// quotaCache is the one place that answers "do we have a fresh snapshot, and may we refresh it
// now". Every provider used to spell this out again: TTL when filled, retry backoff when empty,
// and a single-flight flag so a slow agent handshake cannot pile up.
type quotaCache struct {
	mu          sync.Mutex
	quota       *sidekickv1.QuotaInfo
	fetched     time.Time
	lastAttempt time.Time
	inFlight    chan struct{}
}

// get returns whatever is cached right now and, when the entry is stale, refreshes it in the
// background. A caller therefore never blocks on a provider; the next poll gets the result.
// factory != nil means a test or replay harness owns the work, so no background fetch starts.
func (c *quotaCache) get(
	ttl time.Duration,
	retryAfter time.Duration,
	factory CommandFactory,
	fetch func(context.Context) *sidekickv1.QuotaInfo,
) *sidekickv1.QuotaInfo {
	c.mu.Lock()
	cached := c.quota
	fetched := c.fetched
	var stale bool
	if cached == nil {
		stale = c.lastAttempt.IsZero() || time.Since(c.lastAttempt) >= retryAfter
	} else {
		stale = fetched.IsZero() || time.Since(fetched) >= ttl
	}
	// A failed refresh keeps the last good value and still observes backoff.
	retryOK := c.lastAttempt.IsZero() || !c.lastAttempt.After(fetched) || time.Since(c.lastAttempt) >= retryAfter
	warm := stale && retryOK && c.inFlight == nil && factory == nil
	if warm {
		c.inFlight = make(chan struct{})
	}
	c.mu.Unlock()

	if warm {
		go func() {
			defer func() {
				c.mu.Lock()
				close(c.inFlight)
				c.inFlight = nil
				c.mu.Unlock()
			}()
			q := fetch(context.Background())
			c.mu.Lock()
			c.lastAttempt = time.Now()
			if q != nil {
				c.quota = q
				c.fetched = time.Now()
			}
			c.mu.Unlock()
		}()
	}
	return cached
}

func mergeNewerQuota(out map[string]*sidekickv1.QuotaInfo, tool string, q *sidekickv1.QuotaInfo) {
	if q != nil && (out[tool] == nil || q.GetUpdatedUnixMs() > out[tool].GetUpdatedUnixMs()) {
		out[tool] = proto.Clone(q).(*sidekickv1.QuotaInfo)
	}
}

func fillQuota(
	out map[string]*sidekickv1.QuotaInfo,
	tool string,
	cache *quotaCache,
	ttl time.Duration,
	retryAfter time.Duration,
	factory CommandFactory,
	fetch func(context.Context) *sidekickv1.QuotaInfo,
) {
	if live := out[tool]; live != nil && time.Since(time.UnixMilli(live.GetUpdatedUnixMs())) < ttl {
		return
	}
	mergeNewerQuota(out, tool, cache.get(ttl, retryAfter, factory, fetch))
}

// Session refresh joins the same in-flight request as the dashboard. Push
// its result to the subscribed session without waiting for the next list poll.
func (b *sessionBase) refreshProviderQuota(ctx context.Context) {
	var cache *quotaCache
	var ttl time.Duration
	var fetch func(context.Context) *sidekickv1.QuotaInfo
	switch b.tool {
	case "opencode":
		cache, ttl, fetch = &opencodeQuotaCache, opencodeQuotaTTL, fetchOpenCodeQuota
	case "devin":
		cache, ttl, fetch = &devinQuotaCache, devinQuotaTTL, fetchDevinQuota
	case "grok":
		cache, ttl, fetch = &grokQuotaCache, grokQuotaTTL, fetchGrokQuota
	case "claude":
		cache, ttl, fetch = &claudeQuotaCache, claudeQuotaTTL, fetchClaudeQuota
	default:
		return
	}
	cache.get(ttl, grokQuotaFailureRetryAfter, b.cmdFactory, fetch)
	b.publishCachedQuota(ctx, cache)
}

func (b *sessionBase) publishCachedQuota(ctx context.Context, cache *quotaCache) {
	cache.mu.Lock()
	done := cache.inFlight
	cache.mu.Unlock()
	if done != nil {
		select {
		case <-done:
		case <-ctx.Done():
			return
		}
	}
	cache.mu.Lock()
	q := cache.quota
	cache.mu.Unlock()
	if q != nil && !b.isClosed() {
		b.setQuota(q)
	}
}

func (s *claudeRPCSession) RefreshUsage(ctx context.Context) { s.refreshProviderQuota(ctx) }
