package runtime

import (
	"context"
	"os/exec"
	"sync/atomic"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestQuotaCacheWarmsOnceAndServesCached(t *testing.T) {
	var calls atomic.Int32
	fetch := func(context.Context) *sidekickv1.QuotaInfo {
		calls.Add(1)
		time.Sleep(20 * time.Millisecond)
		return &sidekickv1.QuotaInfo{Plan: "Pro"}
	}
	cache := &quotaCache{}

	if got := cache.get(time.Minute, time.Minute, nil, fetch); got != nil {
		t.Fatalf("first call must not block for a snapshot, got %+v", got)
	}
	// A burst of polls during the in-flight fetch must not start more work.
	for i := 0; i < 5; i++ {
		_ = cache.get(time.Minute, time.Minute, nil, fetch)
	}
	deadline := time.Now().Add(2 * time.Second)
	var cached *sidekickv1.QuotaInfo
	for time.Now().Before(deadline) {
		if cached = cache.get(time.Minute, time.Minute, nil, fetch); cached != nil {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if cached == nil || cached.Plan != "Pro" {
		t.Fatalf("expected warm snapshot, got %+v", cached)
	}
	if calls.Load() != 1 {
		t.Fatalf("fetch ran %d times, want 1", calls.Load())
	}
}

func TestQuotaCacheRetriesAfterFailureBackoff(t *testing.T) {
	var calls atomic.Int32
	fetch := func(context.Context) *sidekickv1.QuotaInfo {
		calls.Add(1)
		return nil // provider unavailable
	}
	cache := &quotaCache{}
	_ = cache.get(time.Minute, 10*time.Millisecond, nil, fetch)
	time.Sleep(60 * time.Millisecond)
	_ = cache.get(time.Minute, 10*time.Millisecond, nil, fetch)
	deadline := time.Now().Add(time.Second)
	for time.Now().Before(deadline) && calls.Load() < 2 {
		time.Sleep(10 * time.Millisecond)
	}
	if calls.Load() < 2 {
		t.Fatalf("expected a retry after the backoff, got %d calls", calls.Load())
	}
}

func TestQuotaCacheSkipsWorkWhenFactoryOwned(t *testing.T) {
	var calls atomic.Int32
	fetch := func(context.Context) *sidekickv1.QuotaInfo {
		calls.Add(1)
		return &sidekickv1.QuotaInfo{Plan: "X"}
	}
	cache := &quotaCache{}
	factory := CommandFactory(func(context.Context, string, string, []string, map[string]string) (*exec.Cmd, error) {
		return nil, nil
	})
	if got := cache.get(time.Minute, time.Minute, factory, fetch); got != nil {
		t.Fatalf("expected no snapshot, got %+v", got)
	}
	time.Sleep(50 * time.Millisecond)
	if calls.Load() != 0 {
		t.Fatalf("factory-owned cache must not spawn fetches, ran %d", calls.Load())
	}
}

func TestQuotaNewestObservationWins(t *testing.T) {
	m := &Manager{}
	m.RecordQuota("codex", &sidekickv1.QuotaInfo{UpdatedUnixMs: 20})
	m.RecordQuota("codex", &sidekickv1.QuotaInfo{UpdatedUnixMs: 10})
	if m.quotas["codex"].UpdatedUnixMs != 20 {
		t.Fatal("delayed response replaced newer live quota")
	}
	cached := &sidekickv1.QuotaInfo{UpdatedUnixMs: 30}
	c := &quotaCache{quota: cached, fetched: time.Now()}
	fillQuota(m.quotas, "codex", c, time.Minute, time.Minute, nil, nil)
	if got := m.quotas["codex"]; got.UpdatedUnixMs != 30 || got == cached {
		t.Fatalf("expected independent, fresher snapshot, got %v", got)
	}
	mergeNewerQuota(m.quotas, "codex", &sidekickv1.QuotaInfo{UpdatedUnixMs: 25})
	if m.quotas["codex"].UpdatedUnixMs != 30 {
		t.Fatal("older cached snapshot replaced newer quota")
	}
}

func TestSessionQuotaPushJoinsDashboardRefresh(t *testing.T) {
	// Use an isolated cache to avoid contacting the provider.
	var cache quotaCache
	release := make(chan struct{})
	cache.get(time.Minute, time.Minute, nil, func(context.Context) *sidekickv1.QuotaInfo {
		<-release
		return &sidekickv1.QuotaInfo{UpdatedUnixMs: 20, Plan: "current"}
	})
	base := newSessionBase(StartSpec{Tool: "opencode", SID: "test"}, 0)
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	done := make(chan struct{})
	go func() { defer close(done); base.publishCachedQuota(ctx, &cache) }()
	close(release)
	<-done
	base.setQuota(&sidekickv1.QuotaInfo{UpdatedUnixMs: 10, Plan: "older"})
	if got := base.Config().GetQuota().GetPlan(); got != "current" {
		t.Fatalf("quota = %q", got)
	}
}
