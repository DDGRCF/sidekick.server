// Package push delivers privacy-preserving offline wake-up notifications from
// sidekick-relay to paired phones via UnifiedPush or ntfy HTTP endpoints.
// Payloads carry only coarse metadata (event kind, tool, bridge/session ids);
// prompts, code, and chat transcripts never leave the E2E Noise tunnel.
package push

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

const (
	// KindUnifiedPush sends a raw JSON payload directly to a UnifiedPush endpoint.
	KindUnifiedPush = "unifiedpush"
	// KindNtfy sends a human-readable ntfy notification with Title/Priority/Tags headers.
	KindNtfy = "ntfy"

	maxEndpointLen = 2048
)

// Notification is the coarse, transcript-free offline wake-up metadata pushed
// when a paired phone has no active WebSocket connection to the relay.
type Notification struct {
	Version    int    `json:"v"`
	Kind       string `json:"kind"`
	BridgeID   string `json:"bridge_id,omitempty"`
	BridgeName string `json:"bridge_name,omitempty"`
	SessionID  string `json:"sid,omitempty"`
	Tool       string `json:"tool,omitempty"`
	Timestamp  int64  `json:"ts"`
}

// NormalizeKind normalizes and validates a push delivery kind.
func NormalizeKind(raw string) (string, error) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "", KindUnifiedPush:
		return KindUnifiedPush, nil
	case KindNtfy:
		return KindNtfy, nil
	default:
		return "", fmt.Errorf("unsupported push kind %q (want %q or %q)", raw, KindUnifiedPush, KindNtfy)
	}
}

// NormalizeEventKind validates a bridge-reported push notification event kind.
func NormalizeEventKind(raw string) (string, bool) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "approval", "question", "turn_completed", "error", "test":
		return strings.ToLower(strings.TrimSpace(raw)), true
	default:
		return "", false
	}
}

// ValidateEndpoint checks that raw is a safe push endpoint URL. Unless
// allowPrivate is true (tests), non-HTTPS schemes and private/loopback hosts
// are rejected to prevent SSRF via the relay server.
func ValidateEndpoint(raw string, allowPrivate bool) (string, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return "", errors.New("empty push endpoint")
	}
	if len(trimmed) > maxEndpointLen {
		return "", errors.New("push endpoint too long")
	}
	u, err := url.Parse(trimmed)
	if err != nil {
		return "", fmt.Errorf("invalid push endpoint URL: %w", err)
	}
	scheme := strings.ToLower(u.Scheme)
	if scheme != "https" && (!allowPrivate || scheme != "http") {
		return "", errors.New("push endpoint must use https://")
	}
	if u.User != nil {
		return "", errors.New("push endpoint must not embed credentials")
	}
	host := u.Hostname()
	if host == "" {
		return "", errors.New("push endpoint missing host")
	}
	if !allowPrivate {
		if strings.EqualFold(host, "localhost") || strings.HasSuffix(strings.ToLower(host), ".local") {
			return "", errors.New("push endpoint cannot target localhost")
		}
		if ip := net.ParseIP(host); ip != nil && isBlockedIP(ip) {
			return "", errors.New("push endpoint cannot target private or loopback IP")
		}
	}
	return u.String(), nil
}

func isBlockedIP(ip net.IP) bool {
	return ip.IsLoopback() ||
		ip.IsPrivate() ||
		ip.IsLinkLocalUnicast() ||
		ip.IsLinkLocalMulticast() ||
		ip.IsMulticast() ||
		ip.IsUnspecified()
}

// Sender dispatches offline push notifications with per-session rate limiting
// and SSRF-hardened outbound dialing.
type Sender struct {
	Client       *http.Client
	AllowPrivate bool
	Cooldown     time.Duration

	mu       sync.Mutex
	lastSent map[string]time.Time
}

// NewSender creates a Sender with SSRF-protected dialing and a 15-second
// per-session/kind cooldown.
func NewSender() *Sender {
	s := &Sender{
		Cooldown: 15 * time.Second,
		lastSent: make(map[string]time.Time),
	}
	dialer := &net.Dialer{Timeout: 4 * time.Second, KeepAlive: 30 * time.Second}
	tr := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			if !s.AllowPrivate {
				host, port, err := net.SplitHostPort(addr)
				if err != nil {
					return nil, err
				}
				ips, err := net.DefaultResolver.LookupIPAddr(ctx, host)
				if err != nil {
					return nil, err
				}
				var safeIP string
				for _, ip := range ips {
					if !isBlockedIP(ip.IP) {
						safeIP = ip.IP.String()
						break
					}
				}
				if safeIP == "" {
					return nil, errors.New("push endpoint resolved only to blocked private/loopback addresses")
				}
				addr = net.JoinHostPort(safeIP, port)
			}
			return dialer.DialContext(ctx, network, addr)
		},
		TLSHandshakeTimeout:   4 * time.Second,
		ResponseHeaderTimeout: 6 * time.Second,
	}
	s.Client = &http.Client{
		Timeout:   8 * time.Second,
		Transport: tr,
		CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
			return http.ErrUseLastResponse
		},
	}
	return s
}

// Allow checks and updates the per-device/session/kind cooldown. Test pushes
// always bypass throttling.
func (s *Sender) Allow(deviceID string, n Notification) bool {
	if s == nil || n.Kind == "test" {
		return true
	}
	cd := s.Cooldown
	if cd <= 0 {
		cd = 15 * time.Second
	}
	if n.Kind == "approval" || n.Kind == "question" {
		if cd > 3*time.Second {
			cd = 3 * time.Second
		}
	}
	key := deviceID + "\x00" + n.BridgeID + "\x00" + n.SessionID + "\x00" + n.Kind
	now := time.Now()
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.lastSent == nil {
		s.lastSent = make(map[string]time.Time)
	}
	if prev, ok := s.lastSent[key]; ok && now.Sub(prev) < cd {
		return false
	}
	s.lastSent[key] = now
	if len(s.lastSent) > 2048 {
		for k, ts := range s.lastSent {
			if now.Sub(ts) > time.Minute {
				delete(s.lastSent, k)
			}
		}
	}
	return true
}

// Send delivers n to endpoint according to pushKind ("unifiedpush" or "ntfy").
func (s *Sender) Send(ctx context.Context, deviceID, endpoint, pushKind string, n Notification) error {
	if s == nil {
		return errors.New("push sender unavailable")
	}
	cleanURL, err := ValidateEndpoint(endpoint, s.AllowPrivate)
	if err != nil {
		return err
	}
	kind, err := NormalizeKind(pushKind)
	if err != nil {
		return err
	}
	if n.Version == 0 {
		n.Version = 1
	}
	if n.Timestamp == 0 {
		n.Timestamp = time.Now().UnixMilli()
	}
	if !s.Allow(deviceID, n) {
		return nil
	}

	// Both channels carry the same JSON envelope: the phone parses kind/bridge/sid
	// from the body, so an ntfy-delivered event and a UnifiedPush one produce the
	// exact same notification channel and deep link. ntfy additionally gets
	// human-readable Title/Priority/Tags headers for its own clients.
	raw, merr := json.Marshal(n)
	if merr != nil {
		return merr
	}
	body := raw
	contentType := "application/json"
	headers := map[string]string{}
	if kind == KindNtfy {
		title, prio, tags := formatNtfy(n)
		// text/plain keeps the JSON as the message body; ntfy treats a
		// application/json publish as a root-level publish and would drop the
		// topic from the URL.
		contentType = "text/plain; charset=utf-8"
		headers["Title"] = title
		headers["Priority"] = prio
		headers["Tags"] = tags
	}

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, cleanURL, bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", contentType)
	req.Header.Set("User-Agent", "sidekick-relay/1")
	for k, v := range headers {
		req.Header.Set(k, v)
	}
	client := s.Client
	if client == nil {
		client = http.DefaultClient
	}
	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer func() {
		_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, 4096))
		_ = resp.Body.Close()
	}()
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("push endpoint returned HTTP %d", resp.StatusCode)
	}
	return nil
}

func formatNtfy(n Notification) (title, priority, tags string) {
	tool := strings.TrimSpace(n.Tool)
	if tool == "" {
		tool = "Agent"
	}
	bridge := strings.TrimSpace(n.BridgeName)
	prefix := tool
	if bridge != "" {
		prefix = bridge + " · " + tool
	}
	switch n.Kind {
	case "approval":
		return prefix + " · Waiting for approval", "4", "warning"
	case "question":
		return prefix + " · Waiting for input", "4", "question"
	case "error":
		return prefix + " · Session error", "4", "x"
	case "test":
		return "OMS · Offline push ready", "3", "white_check_mark"
	default:
		return prefix + " · Turn completed", "3", "sparkles"
	}
}
