package runtime

import "testing"

func TestParseClaudeUsageJSONObjectShape(t *testing.T) {
	raw := []byte(`{
		"five_hour": {"utilization": 0.42, "resets_at": "2026-12-11T12:00:00Z"},
		"seven_day": {"utilization": 78, "resets_at": 1797000000},
		"unknown_window": {"utilization": 0.9}
	}`)
	info := parseClaudeUsageJSON(raw, 1000)
	if info == nil {
		t.Fatal("expected parsed quota")
	}
	if len(info.Windows) != 2 {
		t.Fatalf("windows = %d, want 2", len(info.Windows))
	}
	if info.Windows[0].Label != "5h" || info.Windows[0].UsedPercent != 42 {
		t.Fatalf("unexpected 5h window: %+v", info.Windows[0])
	}
	if info.Windows[0].WindowMinutes != 300 || info.Windows[0].ResetsAtUnixSec == 0 {
		t.Fatalf("5h window metadata: %+v", info.Windows[0])
	}
	if info.Windows[1].Label != "7d" || info.Windows[1].UsedPercent != 78 {
		t.Fatalf("unexpected 7d window: %+v", info.Windows[1])
	}
}

func TestParseClaudeUsageJSONListShape(t *testing.T) {
	raw := []byte(`{"limits":[{"name":"weekly","utilization":31,"resets_at":1797000000}]}`)
	info := parseClaudeUsageJSON(raw, 5)
	if info == nil || len(info.Windows) != 1 {
		t.Fatalf("unexpected: %+v", info)
	}
	if info.Windows[0].Label != "7d" || info.Windows[0].UsedPercent != 31 {
		t.Fatalf("window: %+v", info.Windows[0])
	}
}

func TestParseClaudeUsageJSONRejectsUnknownShape(t *testing.T) {
	if parseClaudeUsageJSON([]byte(`{"foo":{"bar":1}}`), 1) != nil {
		t.Fatal("unknown window names must not become a quota snapshot")
	}
	if parseClaudeUsageJSON(nil, 1) != nil {
		t.Fatal("nil payload must not become a snapshot")
	}
}

func TestParseClaudeUsageJSONKeepsPlanOnly(t *testing.T) {
	info := parseClaudeUsageJSON([]byte(`{"plan":"pro"}`), 1)
	if info == nil || info.Plan != "pro" || len(info.Windows) != 0 {
		t.Fatalf("unexpected: %+v", info)
	}
}
