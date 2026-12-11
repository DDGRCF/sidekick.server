package runtime

import (
	"context"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// quotaCache is the one place that answers "do we have a fresh snapshot, and may we refresh it
// now". Every provider used to spell this out again: TTL when filled, retry backoff when empty,
// and a single-flight flag so a slow agent handshake cannot pile up.
type quotaCache struct {
	mu          sync.Mutex
	quota       *sidekickv1.QuotaInfo
	fetched     time.Time
	lastAttempt time.Time
	inFlight    bool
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
	warm := stale && !c.inFlight && factory == nil
	if warm {
		c.inFlight = true
	}
	c.mu.Unlock()

	if warm {
		go func() {
			defer func() {
				c.mu.Lock()
				c.inFlight = false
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

// fillQuota copies a provider snapshot into the ToolQuotas result map when that tool has no
// per-session quota of its own. It keeps ToolQuotas readable as providers are added.
func fillQuota(
	out map[string]*sidekickv1.QuotaInfo,
	tool string,
	cache *quotaCache,
	ttl time.Duration,
	retryAfter time.Duration,
	factory CommandFactory,
	fetch func(context.Context) *sidekickv1.QuotaInfo,
) {
	if _, ok := out[tool]; ok {
		return
	}
	if q := cache.get(ttl, retryAfter, factory, fetch); q != nil {
		out[tool] = q
	}
}
