package runtime

import "testing"

func TestParseDevinUserStatusJSON(t *testing.T) {
	raw := []byte(`{"userStatus":{"planStatus":{
		"dailyQuotaRemainingPercent": 80,
		"weeklyQuotaRemainingPercent": 62.5,
		"dailyQuotaResetAtUnix": 1796976000,
		"weeklyQuotaResetAtUnix": 1797148800,
		"overageBalanceMicros": -318080,
		"planInfo": {"planName": "Pro", "teamsTier": "TEAMS_TIER_DEVIN_PRO"}
	}}}`)
	info := parseDevinUserStatusJSON(raw, 42)
	if info == nil {
		t.Fatal("expected a quota snapshot")
	}
	if info.Plan != "Pro" {
		t.Fatalf("plan = %q", info.Plan)
	}
	if len(info.Windows) != 2 {
		t.Fatalf("windows = %d, want 2", len(info.Windows))
	}
	if info.Windows[0].Label != "7d" || info.Windows[0].UsedPercent != 38 {
		t.Fatalf("weekly window: %+v", info.Windows[0])
	}
	if info.Windows[1].Label != "1d" || info.Windows[1].UsedPercent != 20 {
		t.Fatalf("daily window: %+v", info.Windows[1])
	}
	if info.Windows[0].ResetsAtUnixSec != 1797148800 {
		t.Fatalf("weekly reset = %d", info.Windows[0].ResetsAtUnixSec)
	}
	if info.UpdatedUnixMs != 42 || info.Summary == "" {
		t.Fatalf("unexpected info: %+v", info)
	}
}

func TestParseDevinUserStatusJSONHonoursHiddenWindows(t *testing.T) {
	raw := []byte(`{"userStatus":{"planStatus":{
		"weeklyQuotaRemainingPercent": 100,
		"planInfo": {"planName": "Free", "hideWeeklyQuota": true}
	}}}`)
	info := parseDevinUserStatusJSON(raw, 1)
	if info == nil {
		t.Fatal("plan-only payload should still produce a snapshot")
	}
	if len(info.Windows) != 0 {
		t.Fatalf("hidden window leaked: %+v", info.Windows)
	}
	if info.Plan != "Free" {
		t.Fatalf("plan = %q", info.Plan)
	}
}

func TestParseDevinUserStatusJSONRejectsGarbage(t *testing.T) {
	if parseDevinUserStatusJSON([]byte(`{}`), 1) != nil {
		t.Fatal("empty payload must not become a snapshot")
	}
	if parseDevinUserStatusJSON(nil, 1) != nil {
		t.Fatal("nil payload must not become a snapshot")
	}
}
