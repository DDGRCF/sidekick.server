package runtime

import (
	"encoding/json"
	"testing"
)

func TestParseGrokBillingJSON(t *testing.T) {
	raw := json.RawMessage(`{
		"config": {
			"currentPeriod": {"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-12-08T00:00:00+00:00","end":"2026-12-15T00:00:00+00:00"},
			"onDemandCap": {"val": 10},
			"onDemandUsed": {"val": 2.5},
			"prepaidBalance": {"val": 0},
			"isUnifiedBillingUser": true
		},
		"subscription_tier": "Free"
	}`)
	info := parseGrokBillingJSON(raw, 1_000)
	if info == nil {
		t.Fatal("expected parsed quota")
	}
	if info.Plan != "Free" {
		t.Fatalf("plan = %q", info.Plan)
	}
	if len(info.Windows) != 1 {
		t.Fatalf("windows = %d, want 1", len(info.Windows))
	}
	win := info.Windows[0]
	if win.UsedPercent != 25 {
		t.Fatalf("used_percent = %d, want 25", win.UsedPercent)
	}
	if win.WindowMinutes != 7*24*60 {
		t.Fatalf("window_minutes = %d", win.WindowMinutes)
	}
	if win.ResetsAtUnixSec == 0 {
		t.Fatal("expected reset timestamp from period end")
	}
	if info.UpdatedUnixMs != 1_000 {
		t.Fatalf("updated = %d", info.UpdatedUnixMs)
	}
}

func TestParseGrokBillingJSONUnknownCapKeepsZeroPercent(t *testing.T) {
	raw := json.RawMessage(`{"config":{"currentPeriod":{"end":"2026-12-15T00:00:00Z"},"onDemandCap":{"val":0},"onDemandUsed":{"val":0}},"subscription_tier":"Pro"}`)
	info := parseGrokBillingJSON(raw, 5)
	if info == nil || len(info.Windows) != 1 {
		t.Fatalf("expected one window, got %+v", info)
	}
	if info.Windows[0].UsedPercent != 0 {
		t.Fatalf("used_percent = %d, want 0", info.Windows[0].UsedPercent)
	}
	if info.Plan != "Pro" {
		t.Fatalf("plan = %q", info.Plan)
	}
}

func TestParseGrokBillingJSONRejectsGarbage(t *testing.T) {
	if parseGrokBillingJSON(json.RawMessage(`{}`), 1) != nil {
		t.Fatal("empty payload must not produce a quota snapshot")
	}
	if parseGrokBillingJSON(nil, 1) != nil {
		t.Fatal("nil payload must not produce a quota snapshot")
	}
}
