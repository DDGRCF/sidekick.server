package auth

import (
	"sync"
	"time"
)

const (
	bucketIdleTTL     = 10 * time.Minute
	maxRateLimitKeys  = 10_000
	sweepIntervalMask = 0xff
)

type bucket struct {
	tokens float64
	last   time.Time
}

// RateLimiter implements a simple per-key token-bucket rate limiter.
type RateLimiter struct {
	mu      sync.Mutex
	rate    float64 // tokens per second
	burst   float64
	ops     uint64
	buckets map[string]*bucket
}

// NewRateLimiter creates a token-bucket rate limiter.
func NewRateLimiter(perMinute, burst int) *RateLimiter {
	return &RateLimiter{
		rate:    float64(perMinute) / 60.0,
		burst:   float64(burst),
		buckets: make(map[string]*bucket),
	}
}

func (r *RateLimiter) pruneLocked(now time.Time) {
	for k, b := range r.buckets {
		if now.Sub(b.last) > bucketIdleTTL {
			delete(r.buckets, k)
		}
	}
	if len(r.buckets) < maxRateLimitKeys {
		return
	}
	// Evict the oldest bucket when still over cap to bound memory under header floods.
	var oldestKey string
	var oldestTime time.Time
	first := true
	for k, b := range r.buckets {
		if first || b.last.Before(oldestTime) {
			oldestKey = k
			oldestTime = b.last
			first = false
		}
	}
	if !first {
		delete(r.buckets, oldestKey)
	}
}

// Allow consumes one token for key, returning false if rate limited.
func (r *RateLimiter) Allow(key string) bool {
	if r == nil || key == "" {
		return true
	}
	now := time.Now()
	r.mu.Lock()
	defer r.mu.Unlock()
	r.ops++
	if (r.ops&sweepIntervalMask) == 0 || len(r.buckets) >= maxRateLimitKeys {
		r.pruneLocked(now)
	}
	b, ok := r.buckets[key]
	if !ok {
		r.buckets[key] = &bucket{tokens: r.burst - 1, last: now}
		return true
	}
	elapsed := now.Sub(b.last).Seconds()
	b.last = now
	b.tokens += elapsed * r.rate
	if b.tokens > r.burst {
		b.tokens = r.burst
	}
	if b.tokens < 1 {
		return false
	}
	b.tokens--
	return true
}
