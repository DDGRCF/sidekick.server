package auth

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/logging"
	"github.com/DDGRCF/sidekick.server/internal/store"
	"github.com/pquerna/otp/totp"
)

func newTestAuthEnv(t *testing.T, requireTOTP bool) (*Server, http.Handler, *store.Store) {
	t.Helper()
	st, err := store.Open(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = st.Close()
	})
	if err := st.Migrate(context.Background()); err != nil {
		t.Fatal(err)
	}

	priv, err := LoadOrCreateEd25519Key(filepath.Join(t.TempDir(), "jwt.pem"))
	if err != nil {
		t.Fatal(err)
	}

	fakeGH := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/login/oauth/access_token":
			_ = r.ParseForm()
			code := r.FormValue("code")
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]string{"access_token": "gh_" + code})
		case "/user":
			authz := r.Header.Get("Authorization")
			w.Header().Set("Content-Type", "application/json")
			if authz == "Bearer gh_blocked_code" {
				_ = json.NewEncoder(w).Encode(map[string]any{"id": 999, "login": "evil"})
				return
			}
			_ = json.NewEncoder(w).Encode(map[string]any{"id": 42, "login": "alice", "name": "Alice"})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	t.Cleanup(fakeGH.Close)

	cfg := config.DefaultRelayConfig()
	cfg.PublicURL = "http://relay.local"
	cfg.GHClientID = "cid"
	cfg.GHClientSecret = "csec"
	cfg.GHAllowedLogins = []string{"alice"}
	cfg.AdminLogins = []string{"alice"}
	cfg.RequireTOTP = requireTOTP

	srv := NewServer(cfg, st, priv)
	srv.GitHubWebURL = fakeGH.URL
	srv.GitHubAPIURL = fakeGH.URL
	return srv, srv.Router(), st
}

func doJSON(t *testing.T, h http.Handler, method, path, bearer string, body any) *httptest.ResponseRecorder {
	t.Helper()
	var buf bytes.Buffer
	if body != nil {
		if err := json.NewEncoder(&buf).Encode(body); err != nil {
			t.Fatal(err)
		}
	}
	req := httptest.NewRequest(method, path, &buf)
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if bearer != "" {
		req.Header.Set("Authorization", "Bearer "+bearer)
	}
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	return rec
}

func TestOAuthWhitelistDeviceFlowTokenReplayAndAdmin(t *testing.T) {
	_, h, st := newTestAuthEnv(t, false)

	// 1. OAuth start -> redirect to GitHub with state.
	startRec := doJSON(t, h, http.MethodGet, "/auth/github/start", "", nil)
	if startRec.Code != http.StatusFound {
		t.Fatalf("start status = %d", startRec.Code)
	}
	loc, err := url.Parse(startRec.Header().Get("Location"))
	if err != nil {
		t.Fatal(err)
	}
	stateTok := loc.Query().Get("state")

	// 2. Callback with allowlisted user -> 200 tokens.
	cbRec := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(stateTok), "", nil)
	if cbRec.Code != http.StatusOK {
		t.Fatalf("callback status = %d body=%s", cbRec.Code, cbRec.Body.String())
	}
	var tokResp struct {
		AccessToken  string `json:"access_token"`
		RefreshToken string `json:"refresh_token"`
	}
	_ = json.Unmarshal(cbRec.Body.Bytes(), &tokResp)
	if tokResp.AccessToken == "" || tokResp.RefreshToken == "" {
		t.Fatalf("missing tokens: %s", cbRec.Body.String())
	}

	// 3. Blocked user -> 403 + audit event.
	start2 := doJSON(t, h, http.MethodGet, "/auth/github/start", "", nil)
	loc2, _ := url.Parse(start2.Header().Get("Location"))
	cbBlocked := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=blocked_code&state="+url.QueryEscape(loc2.Query().Get("state")), "", nil)
	if cbBlocked.Code != http.StatusForbidden {
		t.Fatalf("blocked callback = %d, want 403", cbBlocked.Code)
	}
	evs, _ := st.ListAuditEvents(context.Background(), 10, 0)
	if len(evs) == 0 || evs[0].Event != "login_denied" {
		t.Fatalf("expected login_denied audit event, got %+v", evs)
	}

	// 4. Refresh rotation and replay detection.
	ref1 := doJSON(t, h, http.MethodPost, "/auth/token/refresh", "", map[string]string{"refresh_token": tokResp.RefreshToken})
	if ref1.Code != http.StatusOK {
		t.Fatalf("refresh1 = %d %s", ref1.Code, ref1.Body.String())
	}
	var ref1Body map[string]any
	_ = json.Unmarshal(ref1.Body.Bytes(), &ref1Body)
	newRT := ref1Body["refresh_token"].(string)

	// Replay old refresh token -> 401 and family revoked (so newRT also fails).
	replay := doJSON(t, h, http.MethodPost, "/auth/token/refresh", "", map[string]string{"refresh_token": tokResp.RefreshToken})
	if replay.Code != http.StatusUnauthorized {
		t.Fatalf("replay = %d, want 401", replay.Code)
	}
	afterReplay := doJSON(t, h, http.MethodPost, "/auth/token/refresh", "", map[string]string{"refresh_token": newRT})
	if afterReplay.Code != http.StatusUnauthorized {
		t.Fatalf("newRT after replay = %d, want 401", afterReplay.Code)
	}

	// 5. Device authorization flow + enroll guard.
	dcRec := doJSON(t, h, http.MethodPost, "/auth/device/code", "", nil)
	if dcRec.Code != http.StatusOK {
		t.Fatalf("device/code = %d", dcRec.Code)
	}
	var dcBody struct {
		DeviceCode string `json:"device_code"`
		UserCode   string `json:"user_code"`
	}
	_ = json.Unmarshal(dcRec.Body.Bytes(), &dcBody)

	// Unapproved poll -> pending (202).
	poll1 := doJSON(t, h, http.MethodPost, "/auth/device/token", "", map[string]string{"device_code": dcBody.DeviceCode})
	if poll1.Code != http.StatusAccepted {
		t.Fatalf("pending poll = %d", poll1.Code)
	}

	// Approve with authenticated user.
	appRec := doJSON(t, h, http.MethodPost, "/auth/device/approve", tokResp.AccessToken, map[string]string{"user_code": dcBody.UserCode})
	if appRec.Code != http.StatusOK {
		t.Fatalf("approve = %d %s", appRec.Code, appRec.Body.String())
	}
	// Duplicate approve rejected.
	appDup := doJSON(t, h, http.MethodPost, "/auth/device/approve", tokResp.AccessToken, map[string]string{"user_code": dcBody.UserCode})
	if appDup.Code != http.StatusConflict {
		t.Fatalf("duplicate approve = %d, want 409", appDup.Code)
	}

	poll2 := doJSON(t, h, http.MethodPost, "/auth/device/token", "", map[string]string{"device_code": dcBody.DeviceCode})
	if poll2.Code != http.StatusOK {
		t.Fatalf("approved poll = %d %s", poll2.Code, poll2.Body.String())
	}
	var cliTok struct {
		AccessToken string `json:"access_token"`
	}
	_ = json.Unmarshal(poll2.Body.Bytes(), &cliTok)

	// Unregistered device cannot call /devices/enroll.
	enrDenied := doJSON(t, h, http.MethodPost, "/devices/enroll", cliTok.AccessToken, nil)
	if enrDenied.Code != http.StatusForbidden {
		t.Fatalf("enroll without device = %d, want 403", enrDenied.Code)
	}

	// Register bridge device -> get device-scoped token -> enroll succeeds.
	devRec := doJSON(t, h, http.MethodPost, "/devices", cliTok.AccessToken, map[string]string{
		"kind": "bridge", "name": "workstation", "pubkey": "pk_bridge",
	})
	if devRec.Code != http.StatusOK {
		t.Fatalf("create device = %d %s", devRec.Code, devRec.Body.String())
	}
	var devBody struct {
		DeviceID    string `json:"device_id"`
		AccessToken string `json:"access_token"`
	}
	_ = json.Unmarshal(devRec.Body.Bytes(), &devBody)

	enrOK := doJSON(t, h, http.MethodPost, "/devices/enroll", devBody.AccessToken, nil)
	if enrOK.Code != http.StatusOK {
		t.Fatalf("enroll = %d %s", enrOK.Code, enrOK.Body.String())
	}

	// Admin endpoints accessible for alice.
	admRec := doJSON(t, h, http.MethodGet, "/admin/users", tokResp.AccessToken, nil)
	if admRec.Code != http.StatusOK {
		t.Fatalf("admin/users = %d", admRec.Code)
	}
}

func TestTOTPFlowReplayAndNonAdminForbidden(t *testing.T) {
	srv, h, st := newTestAuthEnv(t, true)
	srv.Cfg.AdminLogins = []string{"other-admin"}

	startRec := doJSON(t, h, http.MethodGet, "/auth/github/start", "", nil)
	loc, _ := url.Parse(startRec.Header().Get("Location"))
	cbRec := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(loc.Query().Get("state")), "", nil)
	if cbRec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 MFA required, got %d %s", cbRec.Code, cbRec.Body.String())
	}
	var mfaResp struct {
		MFATicket    string `json:"mfa_ticket"`
		TOTPEnrolled bool   `json:"totp_enrolled"`
	}
	_ = json.Unmarshal(cbRec.Body.Bytes(), &mfaResp)
	if mfaResp.TOTPEnrolled || mfaResp.MFATicket == "" {
		t.Fatalf("unexpected mfaResp: %+v", mfaResp)
	}

	// Enroll using mfa_ticket.
	enrollRec := doJSON(t, h, http.MethodPost, "/auth/totp/enroll", "", map[string]string{"mfa_ticket": mfaResp.MFATicket})
	if enrollRec.Code != http.StatusOK {
		t.Fatalf("totp/enroll = %d %s", enrollRec.Code, enrollRec.Body.String())
	}
	var enrollBody struct {
		Secret string `json:"secret"`
	}
	_ = json.Unmarshal(enrollRec.Body.Bytes(), &enrollBody)

	code1, err := totp.GenerateCode(enrollBody.Secret, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	confRec := doJSON(t, h, http.MethodPost, "/auth/totp/confirm", "", map[string]string{
		"mfa_ticket": mfaResp.MFATicket,
		"code":       code1,
	})
	if confRec.Code != http.StatusOK {
		t.Fatalf("totp/confirm = %d %s", confRec.Code, confRec.Body.String())
	}
	var confBody struct {
		RecoveryCodes []string `json:"recovery_codes"`
		AccessToken   string   `json:"access_token"`
	}
	_ = json.Unmarshal(confRec.Body.Bytes(), &confBody)
	if len(confBody.RecoveryCodes) != 10 || confBody.AccessToken == "" {
		t.Fatalf("unexpected confirm response: %s", confRec.Body.String())
	}

	// Non-admin user receives 403 on /admin/*.
	admDenied := doJSON(t, h, http.MethodGet, "/admin/users", confBody.AccessToken, nil)
	if admDenied.Code != http.StatusForbidden {
		t.Fatalf("non-admin /admin/users = %d, want 403", admDenied.Code)
	}

	// Second login -> verify with same code1 rejected (replay), recovery code accepted once.
	start2 := doJSON(t, h, http.MethodGet, "/auth/github/start", "", nil)
	loc2, _ := url.Parse(start2.Header().Get("Location"))
	cb2 := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(loc2.Query().Get("state")), "", nil)
	var mfa2 struct {
		MFATicket string `json:"mfa_ticket"`
	}
	_ = json.Unmarshal(cb2.Body.Bytes(), &mfa2)

	replayRec := doJSON(t, h, http.MethodPost, "/auth/totp/verify", "", map[string]string{
		"mfa_ticket": mfa2.MFATicket,
		"code":       code1,
	})
	if replayRec.Code != http.StatusUnauthorized {
		t.Fatalf("replayed totp code = %d, want 401", replayRec.Code)
	}

	// Recovery code succeeds once, then fails if reused.
	rc := confBody.RecoveryCodes[0]
	verOK := doJSON(t, h, http.MethodPost, "/auth/totp/verify", "", map[string]string{
		"mfa_ticket": mfa2.MFATicket,
		"code":       rc,
	})
	if verOK.Code != http.StatusOK {
		t.Fatalf("recovery code verify = %d %s", verOK.Code, verOK.Body.String())
	}

	// Create another ticket to ensure recovery code is burned.
	_ = st.CreateMFATicket(context.Background(), "t3", func() string {
		u, _ := st.GetUserByGHID(context.Background(), 42)
		return u.ID
	}(), time.Now().Add(time.Minute).UnixMilli())
	verReuse := doJSON(t, h, http.MethodPost, "/auth/totp/verify", "", map[string]string{
		"mfa_ticket": "t3",
		"code":       rc,
	})
	if verReuse.Code != http.StatusUnauthorized {
		t.Fatalf("reused recovery code = %d, want 401", verReuse.Code)
	}
}

func TestAdminUIConsoleRedirectAndMount(t *testing.T) {
	srv, h, _ := newTestAuthEnv(t, false)

	// The embedded console is mounted; a Go-only checkout serves the 503 notice instead.
	uiRec := doJSON(t, h, http.MethodGet, "/admin/ui/", "", nil)
	if uiRec.Code != http.StatusOK && uiRec.Code != http.StatusServiceUnavailable {
		t.Fatalf("admin/ui = %d, want 200 (built) or 503 (not built)", uiRec.Code)
	}
	if ct := uiRec.Header().Get("Content-Type"); !strings.HasPrefix(ct, "text/html") {
		t.Fatalf("admin/ui content-type = %q", ct)
	}

	// The browser console is an allowed redirect target and receives a one-time code.
	consoleURL := srv.Cfg.PublicURL + "/admin/ui/callback/"
	startRec := doJSON(t, h, http.MethodGet, "/auth/github/start?redirect_uri="+url.QueryEscape(consoleURL), "", nil)
	if startRec.Code != http.StatusFound {
		t.Fatalf("start status = %d body=%s", startRec.Code, startRec.Body.String())
	}
	loc, err := url.Parse(startRec.Header().Get("Location"))
	if err != nil {
		t.Fatal(err)
	}
	cbRec := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(loc.Query().Get("state")), "", nil)
	if cbRec.Code != http.StatusFound {
		t.Fatalf("callback status = %d body=%s", cbRec.Code, cbRec.Body.String())
	}
	cbLoc, err := url.Parse(cbRec.Header().Get("Location"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(cbLoc.String(), consoleURL) {
		t.Fatalf("callback location = %q, want prefix %q", cbLoc, consoleURL)
	}
	authCode := cbLoc.Query().Get("code")
	if authCode == "" {
		t.Fatalf("callback location has no code: %q", cbLoc)
	}

	exRec := doJSON(t, h, http.MethodPost, "/auth/token/exchange", "", map[string]string{"code": authCode})
	if exRec.Code != http.StatusOK {
		t.Fatalf("token exchange = %d body=%s", exRec.Code, exRec.Body.String())
	}
	var tok struct {
		AccessToken string `json:"access_token"`
	}
	_ = json.Unmarshal(exRec.Body.Bytes(), &tok)
	if tok.AccessToken == "" {
		t.Fatal("empty access token")
	}

	// Off-origin redirect targets stay rejected.
	badRec := doJSON(t, h, http.MethodGet, "/auth/github/start?redirect_uri="+url.QueryEscape("https://evil.example/admin/ui/callback/"), "", nil)
	if badRec.Code != http.StatusBadRequest {
		t.Fatalf("foreign redirect_uri = %d, want 400", badRec.Code)
	}

	// The UI mount must not shadow the JSON admin API.
	admRec := doJSON(t, h, http.MethodGet, "/admin/users", tok.AccessToken, nil)
	if admRec.Code != http.StatusOK {
		t.Fatalf("admin/users = %d body=%s", admRec.Code, admRec.Body.String())
	}
}

func TestAdminAuditStatsAndUserActivity(t *testing.T) {
	srv, h, st := newTestAuthEnv(t, false)
	ctx := context.Background()

	// Two users, three events: one refusal, two normal, across two days.
	cb := doJSON(t, h, http.MethodGet, "/auth/github/start", "", nil)
	loc, _ := url.Parse(cb.Header().Get("Location"))
	cbRec := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(loc.Query().Get("state")), "", nil)
	if cbRec.Code != http.StatusOK {
		t.Fatalf("callback = %d %s", cbRec.Code, cbRec.Body.String())
	}
	var tok struct {
		AccessToken string `json:"access_token"`
		UserID      string `json:"user_id"`
	}
	_ = json.Unmarshal(cbRec.Body.Bytes(), &tok)

	for _, ev := range []string{"login_oauth", "totp_verified", "login_denied"} {
		if err := st.AddAuditEvent(ctx, tok.UserID, "", ev, "", "203.0.113.9"); err != nil {
			t.Fatal(err)
		}
	}

	users := doJSON(t, h, http.MethodGet, "/admin/users", tok.AccessToken, nil)
	if users.Code != http.StatusOK {
		t.Fatalf("admin/users = %d", users.Code)
	}
	var usersBody struct {
		Users []struct {
			ID          string `json:"id"`
			AuditEvents int64  `json:"audit_events"`
			LastSeenAt  int64  `json:"last_seen_at"`
		} `json:"users"`
	}
	_ = json.Unmarshal(users.Body.Bytes(), &usersBody)
	if len(usersBody.Users) != 1 {
		t.Fatalf("users = %d, want 1", len(usersBody.Users))
	}
	if got := usersBody.Users[0].AuditEvents; got < 3 {
		t.Fatalf("audit_events = %d, want >= 3", got)
	}
	if usersBody.Users[0].LastSeenAt == 0 {
		t.Fatal("last_seen_at not set")
	}

	stats := doJSON(t, h, http.MethodGet, "/admin/audit/stats?days=7", tok.AccessToken, nil)
	if stats.Code != http.StatusOK {
		t.Fatalf("admin/audit/stats = %d %s", stats.Code, stats.Body.String())
	}
	var statsBody struct {
		Days []struct {
			DayStart int64 `json:"day_start"`
			Total    int   `json:"total"`
			Negative int   `json:"negative"`
		} `json:"days"`
	}
	_ = json.Unmarshal(stats.Body.Bytes(), &statsBody)
	if len(statsBody.Days) != 7 {
		t.Fatalf("days = %d, want 7", len(statsBody.Days))
	}
	var total, negative int
	for _, d := range statsBody.Days {
		total += d.Total
		negative += d.Negative
	}
	if total < 3 {
		t.Fatalf("total events = %d, want >= 3", total)
	}
	if negative < 1 {
		t.Fatalf("negative events = %d, want >= 1", negative)
	}
	if statsBody.Days[6].Total == 0 {
		t.Fatal("today bucket is empty, want seeded events")
	}

	// Days are clamped and non-admins stay out.
	clamped := doJSON(t, h, http.MethodGet, "/admin/audit/stats?days=999", tok.AccessToken, nil)
	var clampedBody struct {
		Days []struct{} `json:"days"`
	}
	_ = json.Unmarshal(clamped.Body.Bytes(), &clampedBody)
	if len(clampedBody.Days) != 14 {
		t.Fatalf("clamped days = %d, want default 14", len(clampedBody.Days))
	}
	srv.Cfg.AdminLogins = []string{"someone-else"}
	denied := doJSON(t, h, http.MethodGet, "/admin/audit/stats", tok.AccessToken, nil)
	if denied.Code != http.StatusForbidden {
		t.Fatalf("non-admin stats = %d, want 403", denied.Code)
	}
}

func TestRelayInfoIsPublicAndMinimal(t *testing.T) {
	srv, h, _ := newTestAuthEnv(t, true)

	rec := doJSON(t, h, http.MethodGet, "/auth/relay", "", nil)
	if rec.Code != http.StatusOK {
		t.Fatalf("auth/relay = %d %s", rec.Code, rec.Body.String())
	}
	var body struct {
		PublicURL   string `json:"public_url"`
		RequireTOTP bool   `json:"require_totp"`
	}
	_ = json.Unmarshal(rec.Body.Bytes(), &body)
	if body.PublicURL != srv.Cfg.PublicURL {
		t.Fatalf("public_url = %q, want %q", body.PublicURL, srv.Cfg.PublicURL)
	}
	if !body.RequireTOTP {
		t.Fatal("require_totp should follow relay config")
	}
	// It must not leak secrets or user data.
	for _, leak := range []string{"gh_client_secret", "csec", "jwt", "secret"} {
		if strings.Contains(rec.Body.String(), leak) {
			t.Fatalf("auth/relay leaked %q: %s", leak, rec.Body.String())
		}
	}
}

func TestDevLoginIsOptInAndLoopbackOnly(t *testing.T) {
	srv, h, _ := newTestAuthEnv(t, false)

	// 1. Disabled by default -> 403 even from loopback.
	off := doJSON(t, h, http.MethodPost, "/auth/dev/login", "", nil)
	if off.Code != http.StatusForbidden {
		t.Fatalf("dev login while disabled = %d, want 403", off.Code)
	}

	srv.Cfg.DevLogin = true

	// 2. Enabled, but a non-loopback socket must still be refused.
	remote := httptest.NewRequest(http.MethodPost, "/auth/dev/login", nil)
	remote.RemoteAddr = "203.0.113.7:51234"
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, remote)
	if rec.Code != http.StatusForbidden {
		t.Fatalf("dev login from remote = %d, want 403", rec.Code)
	}

	// 3. Enabled + loopback -> tokens, and the session is really usable.
	req := httptest.NewRequest(http.MethodPost, "/auth/dev/login", nil)
	req.RemoteAddr = "127.0.0.1:51234"
	ok := httptest.NewRecorder()
	h.ServeHTTP(ok, req)
	if ok.Code != http.StatusOK {
		t.Fatalf("dev login from loopback = %d %s", ok.Code, ok.Body.String())
	}
	var tok struct {
		AccessToken string `json:"access_token"`
		UserID      string `json:"user_id"`
	}
	_ = json.Unmarshal(ok.Body.Bytes(), &tok)
	if tok.AccessToken == "" || tok.UserID == "" {
		t.Fatalf("dev login tokens missing: %s", ok.Body.String())
	}
	adm := doJSON(t, h, http.MethodGet, "/admin/users", tok.AccessToken, nil)
	if adm.Code != http.StatusOK {
		t.Fatalf("dev session cannot use admin API: %d %s", adm.Code, adm.Body.String())
	}

	// 4. A spoofed proxy header must not turn a remote socket into loopback.
	spoof := httptest.NewRequest(http.MethodPost, "/auth/dev/login", nil)
	spoof.RemoteAddr = "203.0.113.7:51234"
	spoof.Header.Set("X-Forwarded-For", "127.0.0.1")
	spoofRec := httptest.NewRecorder()
	h.ServeHTTP(spoofRec, spoof)
	if spoofRec.Code != http.StatusForbidden {
		t.Fatalf("spoofed X-Forwarded-For = %d, want 403", spoofRec.Code)
	}

	// 4b. Behind a reverse proxy every socket is loopback, so a proxied request
	// must never be treated as a local one.
	proxied := httptest.NewRequest(http.MethodPost, "/auth/dev/login", nil)
	proxied.RemoteAddr = "127.0.0.1:51234"
	proxied.Header.Set("X-Forwarded-For", "127.0.0.1")
	proxiedRec := httptest.NewRecorder()
	h.ServeHTTP(proxiedRec, proxied)
	if proxiedRec.Code != http.StatusForbidden {
		t.Fatalf("proxied dev login = %d, want 403", proxiedRec.Code)
	}
	if !strings.Contains(proxiedRec.Body.String(), "dev_login_proxied") {
		t.Fatalf("proxied dev login should explain itself: %s", proxiedRec.Body.String())
	}

	// 5. /auth/relay advertises availability only when enabled.
	info := doJSON(t, h, http.MethodGet, "/auth/relay", "", nil)
	if !strings.Contains(info.Body.String(), `"dev_login":false`) {
		t.Fatalf("relay info should hide dev_login from a non-loopback caller: %s", info.Body.String())
	}
}

func TestAccessLogRequestIDAndLevels(t *testing.T) {
	_, h, _ := newTestAuthEnv(t, false)

	// Inbound id is reused so a caller can quote it.
	req := httptest.NewRequest(http.MethodGet, "/auth/relay", nil)
	req.Header.Set("X-Request-Id", "abc12345")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if got := rec.Header().Get("X-Request-Id"); got != "abc12345" {
		t.Fatalf("X-Request-Id = %q, want the inbound value", got)
	}

	// Without one, the middleware mints and echoes a short id.
	rec2 := doJSON(t, h, http.MethodGet, "/auth/relay", "", nil)
	if got := rec2.Header().Get("X-Request-Id"); len(got) == 0 || len(got) > 64 {
		t.Fatalf("generated X-Request-Id = %q", got)
	}

	// Query strings on /auth/* must not reach the log (RedactQuery covers it).
	if got := logging.RedactQuery("/auth/github/callback", "code=secret"); strings.Contains(got, "secret") {
		t.Fatalf("redacted path leaked a code: %q", got)
	}
}

func TestDeviceApprovePageAndRedirectAllowlist(t *testing.T) {
	srv, h, _ := newTestAuthEnv(t, false)

	pageRec := doJSON(t, h, http.MethodGet, "/auth/device/approve", "", nil)
	if pageRec.Code != http.StatusOK {
		t.Fatalf("GET /auth/device/approve = %d, want 200", pageRec.Code)
	}
	if ct := pageRec.Header().Get("Content-Type"); !strings.Contains(ct, "text/html") {
		t.Fatalf("Content-Type = %q, want text/html", ct)
	}
	body := pageRec.Body.String()
	if !strings.Contains(body, "/auth/token/exchange") || !strings.Contains(body, "/auth/device/approve") {
		t.Fatalf("device approve HTML missing expected endpoints")
	}

	approveURL := srv.Cfg.PublicURL + "/auth/device/approve"
	startRec := doJSON(t, h, http.MethodGet, "/auth/github/start?redirect_uri="+url.QueryEscape(approveURL), "", nil)
	if startRec.Code != http.StatusFound {
		t.Fatalf("start status = %d body=%s", startRec.Code, startRec.Body.String())
	}
	loc, err := url.Parse(startRec.Header().Get("Location"))
	if err != nil {
		t.Fatal(err)
	}
	cbRec := doJSON(t, h, http.MethodGet, "/auth/github/callback?code=ok_code&state="+url.QueryEscape(loc.Query().Get("state")), "", nil)
	if cbRec.Code != http.StatusFound {
		t.Fatalf("callback status = %d body=%s", cbRec.Code, cbRec.Body.String())
	}
	cbLoc, err := url.Parse(cbRec.Header().Get("Location"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(cbLoc.String(), approveURL+"?code=") {
		t.Fatalf("callback location = %q, want prefix %q", cbLoc, approveURL+"?code=")
	}
}

type roundTripFunc func(*http.Request) (*http.Response, error)

func (f roundTripFunc) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestDoGitHubRequestRetriesTransientErrors(t *testing.T) {
	srv, _, _ := newTestAuthEnv(t, false)
	attempts := 0
	srv.HTTPClient = &http.Client{
		Transport: roundTripFunc(func(_ *http.Request) (*http.Response, error) {
			attempts++
			if attempts < 3 {
				return nil, errors.New("simulated transient dial timeout")
			}
			rec := httptest.NewRecorder()
			rec.WriteHeader(http.StatusOK)
			_, _ = rec.WriteString(`{"ok":true}`)
			return rec.Result(), nil
		}),
	}
	resp, err := srv.doGitHubRequest(context.Background(), func(ctx context.Context) (*http.Request, error) {
		return http.NewRequestWithContext(ctx, http.MethodGet, "https://github.com/test", nil)
	})
	if err != nil {
		t.Fatalf("doGitHubRequest error = %v", err)
	}
	_ = resp.Body.Close()
	if attempts != 3 {
		t.Fatalf("attempts = %d, want 3", attempts)
	}
}

func TestSecurityTOTPRenrollRejectedAndDisabledEnforced(t *testing.T) {
	srv, h, st := newTestAuthEnv(t, true)
	ctx := context.Background()

	u, err := st.UpsertGitHubUser(ctx, "u-totp", 9001, "victim", "Victim", "")
	if err != nil {
		t.Fatal(err)
	}
	if err := st.SetUserTOTPSecret(ctx, u.ID, "JBSWY3DPEHPK3PXP"); err != nil {
		t.Fatal(err)
	}
	if err := st.EnableUserTOTP(ctx, u.ID, []string{"hash1"}); err != nil {
		t.Fatal(err)
	}
	if err := st.CreateMFATicket(ctx, "ticket-1", u.ID, time.Now().Add(5*time.Minute).UnixMilli()); err != nil {
		t.Fatal(err)
	}

	// Attacker holding mfa_ticket must NOT overwrite an already-enabled TOTP secret.
	rec := doJSON(t, h, http.MethodPost, "/auth/totp/enroll", "", map[string]string{"mfa_ticket": "ticket-1"})
	if rec.Code != http.StatusConflict {
		t.Fatalf("re-enroll on enabled TOTP = %d %s, want 409", rec.Code, rec.Body.String())
	}

	// Disabled user cannot consume device_code or pass resolveUserFromAuthOrTicket.
	if err := st.CreateDeviceCode(ctx, "dc-disabled", "ABCD12", 5, time.Now().Add(5*time.Minute).UnixMilli()); err != nil {
		t.Fatal(err)
	}
	if err := st.ApproveDeviceCode(ctx, "ABCD12", u.ID); err != nil {
		t.Fatal(err)
	}
	if err := st.SetUserDisabled(ctx, u.ID, true); err != nil {
		t.Fatal(err)
	}
	dcRec := doJSON(t, h, http.MethodPost, "/auth/device/token", "", map[string]string{"device_code": "dc-disabled"})
	if dcRec.Code != http.StatusForbidden {
		t.Fatalf("disabled device token = %d %s, want 403", dcRec.Code, dcRec.Body.String())
	}
	_ = srv
}

func TestDeviceCodeTokenConcurrentSingleIssueAndXFFRateLimit(t *testing.T) {
	_, h, st := newTestAuthEnv(t, false)
	ctx := context.Background()
	u, err := st.UpsertGitHubUser(ctx, "u-race", 9002, "racer", "Racer", "")
	if err != nil {
		t.Fatal(err)
	}
	if err := st.CreateDeviceCode(ctx, "dc-once", "ZXCV12", 5, time.Now().Add(5*time.Minute).UnixMilli()); err != nil {
		t.Fatal(err)
	}
	if err := st.ApproveDeviceCode(ctx, "ZXCV12", u.ID); err != nil {
		t.Fatal(err)
	}

	var wg sync.WaitGroup
	var mu sync.Mutex
	okCount := 0
	for i := 0; i < 4; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			r := doJSON(t, h, http.MethodPost, "/auth/device/token", "", map[string]string{"device_code": "dc-once"})
			if r.Code == http.StatusOK {
				mu.Lock()
				okCount++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	if okCount != 1 {
		t.Fatalf("concurrent /auth/device/token issued %d tokens, want 1", okCount)
	}

	// Spoofed X-Forwarded-For from an untrusted remote IP must not bypass /auth rate limiting.
	limited := false
	for i := 0; i < 50; i++ {
		req := httptest.NewRequest(http.MethodGet, "/auth/relay", nil)
		req.RemoteAddr = "198.51.100.77:12345"
		req.Header.Set("X-Forwarded-For", "203.0.113."+string(rune('1'+i%9)))
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code == http.StatusTooManyRequests {
			limited = true
			break
		}
	}
	if !limited {
		t.Fatal("expected spoofed X-Forwarded-For requests from untrusted remote IP to hit 429")
	}

	// Malformed percent escape in redirect_uri must be rejected at /auth/github/start.
	badStart := doJSON(t, h, http.MethodGet, "/auth/github/start?redirect_uri="+url.QueryEscape("https://relay.example.com/admin/ui/%zz"), "", nil)
	if badStart.Code != http.StatusBadRequest {
		t.Fatalf("bad redirect_uri status = %d %s, want 400", badStart.Code, badStart.Body.String())
	}
}
