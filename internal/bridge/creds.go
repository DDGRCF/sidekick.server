package bridge

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"golang.org/x/crypto/curve25519"
)

// DeviceRecord is persisted at ~/.config/sidekick-bridge/device.json (0600).
type DeviceRecord struct {
	DeviceID   string `json:"device_id"`
	RelayURL   string `json:"relay_url"`
	DeviceName string `json:"device_name"`
	Pubkey     string `json:"pubkey"`
}

// ErrAuthFatal marks credential failures that no retry can fix (refresh
// token replayed, revoked, or device revoked) — re-login is required.
var ErrAuthFatal = errors.New("fatal auth error")

// Credentials is persisted at ~/.config/sidekick-bridge/credentials.json (0600).
type Credentials struct {
	AccessToken  string `json:"access_token"`
	RefreshToken string `json:"refresh_token"`
	ExpiresAtMs  int64  `json:"expires_at_ms"`
	UserID       string `json:"user_id"`
}

// IdentityKey holds the bridge's X25519 static keypair.
type IdentityKey struct {
	Private [32]byte
	Public  [32]byte
}

// PubkeyBase64 returns the base64-encoded 32-byte X25519 public key.
func (k IdentityKey) PubkeyBase64() string {
	return base64.StdEncoding.EncodeToString(k.Public[:])
}

// Fingerprint returns the first 12 lowercase hex chars of sha256(pubkey_bytes).
func (k IdentityKey) Fingerprint() string {
	sum := sha256.Sum256(k.Public[:])
	return hex.EncodeToString(sum[:])[:12]
}

// FingerprintFromBase64 computes the 12-char fingerprint from a base64 public key.
func FingerprintFromBase64(b64 string) string {
	b, err := base64.StdEncoding.DecodeString(b64)
	if err != nil {
		return ""
	}
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:])[:12]
}

// LoadOrCreateIdentity reads a 32-byte X25519 private key (base64) from path,
// or generates and saves one with mode 0600 if missing.
func LoadOrCreateIdentity(path string) (IdentityKey, error) {
	var id IdentityKey
	if raw, err := os.ReadFile(path); err == nil {
		b, derr := base64.StdEncoding.DecodeString(strings.TrimSpace(string(raw)))
		if derr != nil || len(b) != 32 {
			return id, errors.New("invalid identity.key")
		}
		copy(id.Private[:], b)
		pub, err := curve25519.X25519(id.Private[:], curve25519.Basepoint)
		if err != nil {
			return id, err
		}
		copy(id.Public[:], pub)
		return id, nil
	} else if !errors.Is(err, os.ErrNotExist) {
		return id, err
	}

	if _, err := rand.Read(id.Private[:]); err != nil {
		return id, err
	}
	// Clamp scalar per RFC 7748.
	id.Private[0] &= 248
	id.Private[31] &= 127
	id.Private[31] |= 64

	pub, err := curve25519.X25519(id.Private[:], curve25519.Basepoint)
	if err != nil {
		return id, err
	}
	copy(id.Public[:], pub)

	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return id, err
	}
	enc := base64.StdEncoding.EncodeToString(id.Private[:]) + "\n"
	if err := os.WriteFile(path, []byte(enc), 0o600); err != nil {
		return id, err
	}
	return id, nil
}

// SaveDevice writes device.json with mode 0600.
func SaveDevice(dir string, dev DeviceRecord) error {
	return writeJSON0600(filepath.Join(dir, "device.json"), dev)
}

// LoadDevice loads device.json from dir.
func LoadDevice(dir string) (DeviceRecord, error) {
	var dev DeviceRecord
	err := readJSON(filepath.Join(dir, "device.json"), &dev)
	return dev, err
}

// SaveCredentials writes credentials.json with mode 0600.
func SaveCredentials(dir string, creds Credentials) error {
	return writeJSON0600(filepath.Join(dir, "credentials.json"), creds)
}

// LoadCredentials loads credentials.json from dir.
func LoadCredentials(dir string) (Credentials, error) {
	var creds Credentials
	err := readJSON(filepath.Join(dir, "credentials.json"), &creds)
	return creds, err
}

func writeJSON0600(path string, v any) error {
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		return err
	}
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		return err
	}
	return os.WriteFile(path, append(b, '\n'), 0o600)
}

func readJSON(path string, out any) error {
	b, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	return json.Unmarshal(b, out)
}

// RelayHTTPURL converts a ws:// or wss:// relay URL to http:// or https://.
func RelayHTTPURL(relayURL string) string {
	u := strings.TrimRight(strings.TrimSpace(relayURL), "/")
	if strings.HasPrefix(u, "wss://") {
		return "https://" + strings.TrimPrefix(u, "wss://")
	}
	if strings.HasPrefix(u, "ws://") {
		return "http://" + strings.TrimPrefix(u, "ws://")
	}
	return u
}

// RelayWSURL converts an http:// or https:// relay URL to ws:// or wss://.
func RelayWSURL(relayURL string) string {
	u := strings.TrimRight(strings.TrimSpace(relayURL), "/")
	if strings.HasPrefix(u, "https://") {
		return "wss://" + strings.TrimPrefix(u, "https://")
	}
	if strings.HasPrefix(u, "http://") {
		return "ws://" + strings.TrimPrefix(u, "http://")
	}
	return u
}

// AuthClient performs login, device registration, token refresh, and logout against relay.
type AuthClient struct {
	HTTPClient *http.Client
	BaseURL    string
	ConfigDir  string
}

// NewAuthClient constructs an AuthClient targeting relayURL and persisting state in configDir.
func NewAuthClient(relayURL, configDir string) *AuthClient {
	return &AuthClient{
		HTTPClient: &http.Client{Timeout: 15 * time.Second},
		BaseURL:    RelayHTTPURL(relayURL),
		ConfigDir:  configDir,
	}
}

// DeviceCodeResp holds the output of POST /auth/device/code.
type DeviceCodeResp struct {
	DeviceCode      string `json:"device_code"`
	UserCode        string `json:"user_code"`
	VerificationURI string `json:"verification_uri"`
	ExpiresIn       int    `json:"expires_in"`
	Interval        int    `json:"interval"`
}

// StartDeviceLogin begins RFC 8628 device authorization.
func (a *AuthClient) StartDeviceLogin(ctx context.Context) (DeviceCodeResp, error) {
	var out DeviceCodeResp
	code, body, err := a.doJSON(ctx, http.MethodPost, "/auth/device/code", "", nil)
	if err != nil {
		return out, err
	}
	if code != http.StatusOK {
		return out, fmt.Errorf("device/code failed (%d): %s", code, string(body))
	}
	if err := json.Unmarshal(body, &out); err != nil {
		return out, err
	}
	return out, nil
}

// ApproveDeviceLoginViaDev approves a pending device user_code using the loopback-only
// POST /auth/dev/login development endpoint on a local relay with dev_login = true.
func (a *AuthClient) ApproveDeviceLoginViaDev(ctx context.Context, userCode string) error {
	code, body, err := a.doJSON(ctx, http.MethodPost, "/auth/dev/login", "", map[string]string{})
	if err != nil {
		return err
	}
	if code != http.StatusOK {
		return fmt.Errorf("dev/login failed (%d): %s", code, string(body))
	}
	var tok Credentials
	if err := json.Unmarshal(body, &tok); err != nil {
		return err
	}
	if tok.AccessToken == "" {
		return fmt.Errorf("dev/login returned empty access_token")
	}
	acode, abody, err := a.doJSON(ctx, http.MethodPost, "/auth/device/approve", tok.AccessToken, map[string]string{
		"user_code": userCode,
	})
	if err != nil {
		return err
	}
	if acode != http.StatusOK {
		return fmt.Errorf("device/approve failed (%d): %s", acode, string(abody))
	}
	return nil
}

// PollAndRegisterDevice polls /auth/device/token until approved, registers the bridge device,
// and persists identity.key, device.json, and credentials.json with mode 0600.
func (a *AuthClient) PollAndRegisterDevice(ctx context.Context, dc DeviceCodeResp, deviceName, wsRelayURL string) (DeviceRecord, Credentials, error) {
	interval := time.Duration(dc.Interval) * time.Second
	if interval <= 0 {
		interval = 5 * time.Second
	}
	var creds Credentials
	for {
		code, body, err := a.doJSON(ctx, http.MethodPost, "/auth/device/token", "", map[string]string{
			"device_code": dc.DeviceCode,
		})
		if err != nil {
			return DeviceRecord{}, Credentials{}, err
		}
		if code == http.StatusOK {
			if err := json.Unmarshal(body, &creds); err != nil {
				return DeviceRecord{}, Credentials{}, err
			}
			break
		}
		if code != http.StatusAccepted {
			return DeviceRecord{}, Credentials{}, fmt.Errorf("device/token failed (%d): %s", code, string(body))
		}
		select {
		case <-ctx.Done():
			return DeviceRecord{}, Credentials{}, ctx.Err()
		case <-time.After(interval):
		}
	}

	idKey, err := LoadOrCreateIdentity(filepath.Join(a.ConfigDir, "identity.key"))
	if err != nil {
		return DeviceRecord{}, Credentials{}, err
	}
	if deviceName == "" {
		deviceName, _ = os.Hostname()
		if deviceName == "" {
			deviceName = "sidekick-bridge"
		}
	}

	code, body, err := a.doJSON(ctx, http.MethodPost, "/devices", creds.AccessToken, map[string]string{
		"kind":   "bridge",
		"name":   deviceName,
		"pubkey": idKey.PubkeyBase64(),
	})
	if err != nil {
		return DeviceRecord{}, Credentials{}, err
	}
	if code != http.StatusOK {
		return DeviceRecord{}, Credentials{}, fmt.Errorf("register device failed (%d): %s", code, string(body))
	}
	var regResp struct {
		DeviceID     string `json:"device_id"`
		AccessToken  string `json:"access_token"`
		RefreshToken string `json:"refresh_token"`
		ExpiresAtMs  int64  `json:"expires_at_ms"`
	}
	if err := json.Unmarshal(body, &regResp); err != nil {
		return DeviceRecord{}, Credentials{}, err
	}
	if regResp.AccessToken != "" {
		creds.AccessToken = regResp.AccessToken
	}
	if regResp.RefreshToken != "" {
		creds.RefreshToken = regResp.RefreshToken
	}
	if regResp.ExpiresAtMs > 0 {
		creds.ExpiresAtMs = regResp.ExpiresAtMs
	}

	if wsRelayURL == "" {
		wsRelayURL = RelayWSURL(a.BaseURL)
	}
	dev := DeviceRecord{
		DeviceID:   regResp.DeviceID,
		RelayURL:   wsRelayURL,
		DeviceName: deviceName,
		Pubkey:     idKey.PubkeyBase64(),
	}
	if err := SaveDevice(a.ConfigDir, dev); err != nil {
		return DeviceRecord{}, Credentials{}, err
	}
	if err := SaveCredentials(a.ConfigDir, creds); err != nil {
		return DeviceRecord{}, Credentials{}, err
	}
	return dev, creds, nil
}

// Refresh rotates the stored access+refresh tokens using /auth/token/refresh.
func (a *AuthClient) Refresh(ctx context.Context, creds Credentials) (Credentials, error) {
	code, body, err := a.doJSON(ctx, http.MethodPost, "/auth/token/refresh", "", map[string]string{
		"refresh_token": creds.RefreshToken,
	})
	if err != nil {
		return Credentials{}, err
	}
	if code != http.StatusOK {
		if code == http.StatusUnauthorized || code == http.StatusForbidden {
			// Refresh-token replay or revocation is unrecoverable without a new
			// login; callers must back off hard instead of hammering rotations.
			return Credentials{}, fmt.Errorf("%w: refresh failed (%d): %s", ErrAuthFatal, code, string(body))
		}
		return Credentials{}, fmt.Errorf("refresh failed (%d): %s", code, string(body))
	}
	var next Credentials
	if err := json.Unmarshal(body, &next); err != nil {
		return Credentials{}, err
	}
	if err := SaveCredentials(a.ConfigDir, next); err != nil {
		return Credentials{}, err
	}
	return next, nil
}

// EnrollResp holds the response from POST /devices/enroll.
type EnrollResp struct {
	EnrollID  string `json:"enroll_id"`
	UserCode  string `json:"user_code"`
	PollToken string `json:"poll_token"`
	ExpiresAt int64  `json:"expires_at"`
}

// EnrollPollResp holds the response from GET /devices/enroll/poll.
type EnrollPollResp struct {
	Status        string `json:"status"`
	UserID        string `json:"user_id,omitempty"`
	PhoneDeviceID string `json:"phone_device_id,omitempty"`
	PhonePubkey   string `json:"phone_pubkey,omitempty"`
}

// CreateEnrollment initiates a bridge pairing enrollment on the relay.
func (a *AuthClient) CreateEnrollment(ctx context.Context, creds Credentials) (EnrollResp, Credentials, error) {
	code, body, err := a.doJSON(ctx, http.MethodPost, "/devices/enroll", creds.AccessToken, nil)
	if err == nil && code == http.StatusUnauthorized && creds.RefreshToken != "" {
		if next, rerr := a.Refresh(ctx, creds); rerr == nil {
			creds = next
			code, body, err = a.doJSON(ctx, http.MethodPost, "/devices/enroll", creds.AccessToken, nil)
		}
	}
	if err != nil {
		return EnrollResp{}, creds, err
	}
	if code != http.StatusOK {
		return EnrollResp{}, creds, fmt.Errorf("devices/enroll failed (%d): %s", code, string(body))
	}
	var out EnrollResp
	if err := json.Unmarshal(body, &out); err != nil {
		return EnrollResp{}, creds, err
	}
	return out, creds, nil
}

// PollEnrollment checks the status of a pending enrollment.
func (a *AuthClient) PollEnrollment(ctx context.Context, creds Credentials, pollToken string) (EnrollPollResp, error) {
	code, body, err := a.doJSON(ctx, http.MethodGet, "/devices/enroll/poll?token="+pollToken, creds.AccessToken, nil)
	if err != nil {
		return EnrollPollResp{}, err
	}
	if code != http.StatusOK {
		return EnrollPollResp{}, fmt.Errorf("enroll/poll failed (%d): %s", code, string(body))
	}
	var out EnrollPollResp
	if err := json.Unmarshal(body, &out); err != nil {
		return EnrollPollResp{}, err
	}
	return out, nil
}

// Logout revokes the bridge device on the relay and removes local device/credentials files.
func (a *AuthClient) Logout(ctx context.Context) error {
	dev, derr := LoadDevice(a.ConfigDir)
	creds, cerr := LoadCredentials(a.ConfigDir)
	if derr == nil && cerr == nil && dev.DeviceID != "" && creds.AccessToken != "" {
		_, _, _ = a.doJSON(ctx, http.MethodDelete, "/devices/"+dev.DeviceID, creds.AccessToken, nil)
	}
	if cerr == nil && creds.RefreshToken != "" {
		_, _, _ = a.doJSON(ctx, http.MethodPost, "/auth/logout", "", map[string]string{"refresh_token": creds.RefreshToken})
	}
	_ = os.Remove(filepath.Join(a.ConfigDir, "device.json"))
	_ = os.Remove(filepath.Join(a.ConfigDir, "credentials.json"))
	return nil
}

func (a *AuthClient) doJSON(ctx context.Context, method, path, bearer string, payload any) (int, []byte, error) {
	var bodyReader io.Reader
	if payload != nil {
		b, err := json.Marshal(payload)
		if err != nil {
			return 0, nil, err
		}
		bodyReader = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, a.BaseURL+path, bodyReader)
	if err != nil {
		return 0, nil, err
	}
	if payload != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	if bearer != "" {
		req.Header.Set("Authorization", "Bearer "+bearer)
	}
	resp, err := a.HTTPClient.Do(req)
	if err != nil {
		return 0, nil, err
	}
	defer func() {
		_ = resp.Body.Close()
	}()
	b, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	return resp.StatusCode, b, err
}
