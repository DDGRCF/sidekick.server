package runtime

import "testing"

func TestParseOpenCodeUsageJSON(t *testing.T) {
	raw := []byte(`{"usage":{"rolling":{"status":"ok","percent":0,"resetsAt":"2026-12-12T13:22:11.554Z"},"weekly":{"status":"ok","percent":85,"resetsAt":"2026-12-14T00:00:00.000Z"},"monthly":{"status":"rate-limited","percent":100,"resetsAt":"2026-12-21T12:58:53.000Z"}}}`)
	info := parseOpenCodeUsageJSON(raw, 123)
	if info == nil {
		t.Fatal("parseOpenCodeUsageJSON returned nil")
	}
	if info.Plan != "" || info.Summary != "" {
		t.Fatalf("plan/summary must stay generic-empty, got plan=%q summary=%q", info.Plan, info.Summary)
	}
	wantPercent := []int32{0, 85, 100}
	wantMinutes := []uint64{300, 10080, 43200}
	if len(info.Windows) != 3 {
		t.Fatalf("windows=%d, want 3", len(info.Windows))
	}
	for i, w := range info.Windows {
		if w.Label != "" {
			t.Fatalf("window %d label=%q, want generic empty", i, w.Label)
		}
		if w.UsedPercent != wantPercent[i] {
			t.Fatalf("window %d used=%d, want %d", i, w.UsedPercent, wantPercent[i])
		}
		if w.WindowMinutes != wantMinutes[i] {
			t.Fatalf("window %d minutes=%d, want %d", i, w.WindowMinutes, wantMinutes[i])
		}
		if w.ResetsAtUnixSec <= 0 {
			t.Fatalf("window %d reset=%d, want positive", i, w.ResetsAtUnixSec)
		}
	}
	if parseOpenCodeUsageJSON(nil, 0) != nil || parseOpenCodeUsageJSON([]byte("{}"), 0) != nil {
		t.Fatal("empty input must behave: nil for nil input, windows-present for {} (all-zero meters)")
	}
}
