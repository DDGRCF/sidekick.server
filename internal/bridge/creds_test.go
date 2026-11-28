package bridge

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestBridgeAuthClientLoginWhoamiLogout(t *testing.T) {
	var approved bool
	var revokedID string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/auth/device/code":
			_ = json.NewEncoder(w).Encode(DeviceCodeResp{
				DeviceCode:      "dc1",
				UserCode:        "ABCD1234",
				VerificationURI: "http://relay.local/auth/device/approve",
				ExpiresIn:       600,
				Interval:        1,
			})
		case r.Method == http.MethodPost && r.URL.Path == "/auth/device/token":
			if !approved {
				approved = true
				w.WriteHeader(http.StatusAccepted)
				_ = json.NewEncoder(w).Encode(map[string]string{"status": "pending"})
				return
			}
			_ = json.NewEncoder(w).Encode(Credentials{
				AccessToken:  "acc1",
				RefreshToken: "ref1",
				ExpiresAtMs:  time.Now().Add(time.Hour).UnixMilli(),
				UserID:       "u1",
			})
		case r.Method == http.MethodPost && r.URL.Path == "/devices":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"device_id":     "dev-bridge-1",
				"access_token":  "acc-dev-1",
				"refresh_token": "ref-dev-1",
				"expires_at_ms": time.Now().Add(time.Hour).UnixMilli(),
			})
		case r.Method == http.MethodDelete && r.URL.Path == "/devices/dev-bridge-1":
			revokedID = "dev-bridge-1"
			_ = json.NewEncoder(w).Encode(map[string]bool{"ok": true})
		default:
			_ = json.NewEncoder(w).Encode(map[string]bool{"ok": true})
		}
	}))
	defer srv.Close()

	cfgDir := t.TempDir()
	client := NewAuthClient(srv.URL, cfgDir)
	ctx := context.Background()

	dc, err := client.StartDeviceLogin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	dc.Interval = 0 // fast test poll
	dev, creds, err := client.PollAndRegisterDevice(ctx, dc, "test-box", "wss://relay.local")
	if err != nil {
		t.Fatal(err)
	}
	if dev.DeviceID != "dev-bridge-1" || creds.AccessToken != "acc-dev-1" {
		t.Fatalf("unexpected dev/creds: %+v %+v", dev, creds)
	}
	if fp := FingerprintFromBase64(dev.Pubkey); len(fp) != 12 {
		t.Fatalf("bad fingerprint: %q", fp)
	}

	for _, name := range []string{"identity.key", "device.json", "credentials.json"} {
		info, err := os.Stat(filepath.Join(cfgDir, name))
		if err != nil {
			t.Fatal(err)
		}
		if info.Mode().Perm() != 0o600 {
			t.Fatalf("%s perm = %o, want 0600", name, info.Mode().Perm())
		}
	}

	if err := client.Logout(ctx); err != nil {
		t.Fatal(err)
	}
	if revokedID != "dev-bridge-1" {
		t.Fatalf("device not revoked on logout: %q", revokedID)
	}
	if _, err := LoadDevice(cfgDir); !os.IsNotExist(err) {
		t.Fatalf("expected device.json removed, got %v", err)
	}
}

func TestApproveDeviceLoginViaDev(t *testing.T) {
	var approvedCode string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/auth/dev/login":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"access_token":  "dev-acc-1",
				"refresh_token": "dev-ref-1",
				"expires_at_ms": time.Now().Add(time.Hour).UnixMilli(),
			})
		case r.Method == http.MethodPost && r.URL.Path == "/auth/device/approve":
			if got := r.Header.Get("Authorization"); got != "Bearer dev-acc-1" {
				t.Fatalf("unexpected auth header: %q", got)
			}
			var body struct {
				UserCode string `json:"user_code"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			approvedCode = body.UserCode
			_ = json.NewEncoder(w).Encode(map[string]bool{"ok": true})
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	client := NewAuthClient(srv.URL, t.TempDir())
	if err := client.ApproveDeviceLoginViaDev(context.Background(), "DEV12345"); err != nil {
		t.Fatal(err)
	}
	if approvedCode != "DEV12345" {
		t.Fatalf("approvedCode = %q, want DEV12345", approvedCode)
	}
}
