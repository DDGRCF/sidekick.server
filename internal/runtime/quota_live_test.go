package runtime

import (
	"context"
	"os"
	"testing"
)

// Live probe: only runs with LIVE_QUOTA=1 so CI never spawns agent binaries.
func TestLiveGrokQuota(t *testing.T) {
	if os.Getenv("LIVE_QUOTA") != "1" {
		t.Skip("set LIVE_QUOTA=1 to probe the local grok CLI")
	}
	q := fetchGrokQuota(context.Background())
	if q == nil {
		t.Fatal("fetchGrokQuota returned nil")
	}
	t.Logf("plan=%q summary=%q windows=%d", q.Plan, q.Summary, len(q.Windows))
	for _, w := range q.Windows {
		t.Logf("window label=%q used=%d%% resets=%d", w.Label, w.UsedPercent, w.ResetsAtUnixSec)
	}
}

func TestLiveClaudeQuota(t *testing.T) {
	if os.Getenv("LIVE_QUOTA") != "1" {
		t.Skip("set LIVE_QUOTA=1 to probe the local claude credentials")
	}
	q := fetchClaudeQuota(context.Background())
	if q == nil {
		t.Fatal("fetchClaudeQuota returned nil (expired/rotated token needs a `claude` run or login)")
	}
	t.Logf("plan=%q windows=%d summary=%q", q.Plan, len(q.Windows), q.Summary)
	for _, w := range q.Windows {
		t.Logf("window label=%q used=%d%% minutes=%d resets=%d", w.Label, w.UsedPercent, w.WindowMinutes, w.ResetsAtUnixSec)
	}
}

func TestLiveDevinQuotaHTTP(t *testing.T) {
	if os.Getenv("LIVE_QUOTA") != "1" {
		t.Skip("set LIVE_QUOTA=1 to probe the local devin credentials")
	}
	q := fetchDevinQuota(context.Background())
	if q == nil {
		t.Fatal("fetchDevinQuota returned nil")
	}
	t.Logf("plan=%q summary=%q windows=%d", q.Plan, q.Summary, len(q.Windows))
	for _, w := range q.Windows {
		t.Logf("window label=%q used=%d%% minutes=%d resets=%d", w.Label, w.UsedPercent, w.WindowMinutes, w.ResetsAtUnixSec)
	}
}

func TestLiveOpenCodeQuota(t *testing.T) {
	if os.Getenv("LIVE_QUOTA") != "1" {
		t.Skip("set LIVE_QUOTA=1 to probe the local opencode-go credentials")
	}
	key, err := readOpenCodeGoKey()
	if err != nil || key == "" {
		t.Skip("no opencode-go credential stored locally")
	}
	q := fetchOpenCodeQuota(context.Background())
	if q == nil {
		t.Fatal("fetchOpenCodeQuota returned nil")
	}
	t.Logf("plan=%q summary=%q windows=%d", q.Plan, q.Summary, len(q.Windows))
	for _, w := range q.Windows {
		t.Logf("window label=%q used=%d%% minutes=%d resets=%d", w.Label, w.UsedPercent, w.WindowMinutes, w.ResetsAtUnixSec)
	}
}
