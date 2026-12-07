package push

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
)

func TestValidateEndpointBlocksUnsafeURLs(t *testing.T) {
	bad := []string{
		"",
		"http://ntfy.sh/topic",
		"https://127.0.0.1/topic",
		"https://10.0.0.1/topic",
		"https://192.168.1.5/topic",
		"https://localhost/topic",
		"https://user:pass@ntfy.sh/topic",
		"ftp://ntfy.sh/topic",
	}
	for _, u := range bad {
		if _, err := ValidateEndpoint(u, false); err == nil {
			t.Fatalf("expected endpoint %q to be rejected", u)
		}
	}
	if got, err := ValidateEndpoint("https://ntfy.sh/my-secret-topic", false); err != nil || got != "https://ntfy.sh/my-secret-topic" {
		t.Fatalf("expected valid https endpoint, got (%q, %v)", got, err)
	}
}

func TestSenderUnifiedPushAndCooldown(t *testing.T) {
	var hits atomic.Int32
	var lastPayload Notification
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		hits.Add(1)
		raw, _ := io.ReadAll(r.Body)
		_ = json.Unmarshal(raw, &lastPayload)
		w.WriteHeader(http.StatusCreated)
	}))
	defer srv.Close()

	sender := NewSender()
	sender.AllowPrivate = true
	sender.Cooldown = time.Minute

	n := Notification{
		Kind:       "turn_completed",
		BridgeID:   "bridge-1",
		BridgeName: "workstation",
		SessionID:  "codex-1",
		Tool:       "codex",
	}
	if err := sender.Send(context.Background(), "phone-1", srv.URL, KindUnifiedPush, n); err != nil {
		t.Fatal(err)
	}
	// Second immediate event for same session/kind is suppressed by cooldown.
	if err := sender.Send(context.Background(), "phone-1", srv.URL, KindUnifiedPush, n); err != nil {
		t.Fatal(err)
	}
	if hits.Load() != 1 {
		t.Fatalf("expected 1 push due to cooldown, got %d", hits.Load())
	}
	if lastPayload.Kind != "turn_completed" || lastPayload.SessionID != "codex-1" || lastPayload.Tool != "codex" {
		t.Fatalf("unexpected payload: %+v", lastPayload)
	}
	// Test pushes bypass cooldown.
	if err := sender.Send(context.Background(), "phone-1", srv.URL, KindUnifiedPush, Notification{Kind: "test"}); err != nil {
		t.Fatal(err)
	}
	if hits.Load() != 2 {
		t.Fatalf("expected test push to bypass cooldown, got %d", hits.Load())
	}
}

func TestSenderNtfyHeaders(t *testing.T) {
	var gotTitle, gotPriority, gotBody string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotTitle = r.Header.Get("Title")
		gotPriority = r.Header.Get("Priority")
		raw, _ := io.ReadAll(r.Body)
		gotBody = string(raw)
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	sender := NewSender()
	sender.AllowPrivate = true

	err := sender.Send(context.Background(), "phone-1", srv.URL, KindNtfy, Notification{
		Kind:       "approval",
		BridgeName: "devbox",
		Tool:       "claude",
		SessionID:  "s-1",
	})
	if err != nil {
		t.Fatal(err)
	}
	if gotPriority != "4" || gotTitle == "" || gotBody == "" {
		t.Fatalf("unexpected ntfy delivery: title=%q priority=%q body=%q", gotTitle, gotPriority, gotBody)
	}
	// The body must stay machine-readable: the phone recovers the notification
	// channel and deep link from it, so a human-readable body would silently
	// downgrade every approval to a "turn completed" alert.
	var decoded Notification
	if err := json.Unmarshal([]byte(gotBody), &decoded); err != nil {
		t.Fatalf("ntfy body is not a JSON envelope: %v (body=%q)", err, gotBody)
	}
	if decoded.Kind != "approval" || decoded.BridgeName != "devbox" || decoded.SessionID != "s-1" || decoded.Tool != "claude" {
		t.Fatalf("unexpected ntfy payload: %+v", decoded)
	}
}
