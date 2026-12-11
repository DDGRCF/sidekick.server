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
