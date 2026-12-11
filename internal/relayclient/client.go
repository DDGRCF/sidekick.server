// Package relayclient maintains the bridge's outbound WSS connection to sidekick-relay,
// performs L1 handshakes, manages per-peer Noise XXpsk3/KK sessions, and reconnects with backoff.
package relayclient

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"log/slog"
	"math/rand/v2"
	"net/http"
	goruntime "runtime"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/audit"
	"github.com/DDGRCF/sidekick.server/internal/bridge"
	"github.com/DDGRCF/sidekick.server/internal/noise"
	"github.com/DDGRCF/sidekick.server/internal/relayhub"
	"github.com/coder/websocket"
	flynnnoise "github.com/flynn/noise"
	"github.com/google/uuid"
)

// FrameHandler handles one decrypted L3 Frame received from peerDeviceID.
type FrameHandler func(ctx context.Context, peerDeviceID string, frame *sidekickv1.Frame)

// Client manages the outbound bridge->relay WSS channel and per-peer Noise sessions.
type Client struct {
	RelayWSURL     string
	DeviceID       string
	ConfigDir      string
	StaticKey      flynnnoise.DHKey
	Peers          *noise.PeerStore
	Audit          *audit.Logger
	Auth           *bridge.AuthClient
	OnFrame        FrameHandler
	OnPeerOffline  func(peerDeviceID string)
	InitialBackoff time.Duration
	MaxBackoff     time.Duration

	mu          sync.Mutex
	conn        *websocket.Conn
	sessions    map[string]*noise.Session
	pendingPSK  []byte
	pendingExp  time.Time
	creds       bridge.Credentials
	onConnected func()

	// writeMu serializes Noise encryption together with websocket writes so
	// nonce allocation order always equals wire order. Without it, concurrent
	// SendFrame callers (replies from the dispatch pool plus streaming events)
	// can interleave chunks — or even single-chunk frames — out of nonce order,
	// which corrupts the ordered AEAD stream and forces a reconnect. Handshake
	// replies take the same mutex so they cannot overtake transport frames.
	// refreshMu single-flights credential rotation. Refresh tokens are
	// single-use: two concurrent rotations would consume the same token twice,
	// and the replay would make the server revoke the whole family.
	refreshMu sync.Mutex
	// authDeadUntil suppresses refresh attempts while credentials are known
	// dead (replay/revoked): retries cannot help and would spam the audit log.
	authDeadUntil time.Time

	writeMu         sync.Mutex
	highPrioWaiters atomic.Int32
	// writeConnFn overrides the low-level websocket write in tests.
	writeConnFn func(ctx context.Context, conn *websocket.Conn, peerID string, payload []byte) error
}

// New constructs a relayclient.Client.
func New(
	relayWSURL, deviceID, configDir string,
	staticKey flynnnoise.DHKey,
	peers *noise.PeerStore,
	aud *audit.Logger,
	authClient *bridge.AuthClient,
	creds bridge.Credentials,
	onFrame FrameHandler,
) *Client {
	return &Client{
		RelayWSURL:     strings.TrimRight(relayWSURL, "/"),
		DeviceID:       deviceID,
		ConfigDir:      configDir,
		StaticKey:      staticKey,
		Peers:          peers,
		Audit:          aud,
		Auth:           authClient,
		OnFrame:        onFrame,
		InitialBackoff: 1 * time.Second,
		MaxBackoff:     15 * time.Second,
		sessions:       make(map[string]*noise.Session),
		creds:          creds,
	}
}

// SetEnrollPSK installs a one-time 32-byte PSK valid until exp for an incoming XXpsk3 handshake.
func (c *Client) SetEnrollPSK(psk []byte, ttl time.Duration) {
	c.mu.Lock()
	defer c.mu.Unlock()
	noise.ZeroBytes(c.pendingPSK)
	c.pendingPSK = append([]byte(nil), psk...)
	c.pendingExp = time.Now().Add(ttl)
}

// ClearEnrollPSK zeroes and clears any pending enrollment PSK.
func (c *Client) ClearEnrollPSK() {
	c.mu.Lock()
	defer c.mu.Unlock()
	noise.ZeroBytes(c.pendingPSK)
	c.pendingPSK = nil
	c.pendingExp = time.Time{}
}

// Run maintains the WSS connection with exponential backoff until ctx cancels.
func (c *Client) Run(ctx context.Context) error {
	go c.proactiveRefresh(ctx)
	backoff := c.InitialBackoff
	if backoff <= 0 {
		backoff = time.Second
	}
	maxBackoff := c.MaxBackoff
	if maxBackoff <= 0 {
		maxBackoff = 15 * time.Second
	}

	attempt := 0
	for {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		start := time.Now()
		attempt++
		err := c.connectOnce(ctx)
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if err != nil {
			slog.Warn("relay connection ended", "attempt", attempt, "uptime", time.Since(start).Round(time.Millisecond).String(), "err", err)
		}
		if time.Since(start) > 10*time.Second {
			backoff = c.InitialBackoff
		}
		// ±20% jitter.
		jitter := 0.8 + rand.Float64()*0.4
		wait := time.Duration(float64(backoff) * jitter)
		slog.Info("relay reconnect scheduled", "attempt", attempt+1, "in", wait.Round(time.Millisecond).String())
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-time.After(wait):
		}
		backoff *= 2
		if backoff > maxBackoff {
			backoff = maxBackoff
		}
	}
}

// refreshTokens rotates the stored credentials exactly once even under
// concurrent callers, and persists them through Auth.Refresh. Fatal failures
// (replay/revoked) latch a cooldown so the reconnect loop backs off instead of
// hammering the relay with dead tokens — every replay re-triggers the server's
// family-revocation audit path.
func (c *Client) refreshTokens(ctx context.Context) error {
	c.refreshMu.Lock()
	defer c.refreshMu.Unlock()
	if time.Now().Before(c.authDeadUntil) {
		return bridge.ErrAuthFatal
	}
	c.mu.Lock()
	cur := c.creds
	c.mu.Unlock()
	// Other bridge CLI processes (login/enroll/ctl) share credentials.json and
	// rotate independently; our in-memory copy can be stale. Disk is written
	// before any rotated token is used, so a differing on-disk refresh token is
	// always NEWER than memory — adopt it instead of replaying our consumed one
	// (which would nuke the whole family server-side).
	if disk, derr := bridge.LoadCredentials(c.ConfigDir); derr == nil &&
		disk.RefreshToken != "" && disk.RefreshToken != cur.RefreshToken &&
		disk.ExpiresAtMs >= cur.ExpiresAtMs {
		cur = disk
		c.mu.Lock()
		c.creds = disk
		c.mu.Unlock()
		// If the adopted access token is still comfortably valid there is
		// nothing to rotate — the other process already did the work.
		if time.Now().UnixMilli() < disk.ExpiresAtMs-60*1000 {
			return nil
		}
	}
	next, err := c.Auth.Refresh(ctx, cur)
	if err != nil {
		if errors.Is(err, bridge.ErrAuthFatal) {
			c.authDeadUntil = time.Now().Add(10 * time.Minute)
			slog.Error("credentials dead (refresh token replayed or revoked); re-login required — backing off 10m", "err", err)
		}
		return err
	}
	c.authDeadUntil = time.Time{}
	c.mu.Lock()
	c.creds = next
	c.mu.Unlock()
	return nil
}

// proactiveRefresh keeps rotating credentials on a timer independent of the
// websocket lifecycle. Access tokens live minutes while connections live
// days, and the persisted refresh token is the ONLY thing that survives a
// restart — if a reactive (on-401) rotation is ever lost (crash between
// rotation and write, or a process killed before persistence), the next boot
// replays a consumed token and the server revokes the whole family, bricking
// the device until manual re-login. Rotating every few minutes bounds how
// stale the on-disk token can ever be.
func (c *Client) proactiveRefresh(ctx context.Context) {
	if c.Auth == nil {
		return
	}
	tick := time.NewTicker(5 * time.Minute)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
			c.mu.Lock()
			exp := c.creds.ExpiresAtMs
			c.mu.Unlock()
			// Refresh when the access token is expired or within 2 minutes of
			// expiry; skip when the current one still has plenty of life.
			if exp > 0 && time.Now().UnixMilli() < exp-2*60*1000 {
				continue
			}
			if err := c.refreshTokens(ctx); err != nil && !errors.Is(err, bridge.ErrAuthFatal) {
				slog.Warn("proactive token refresh failed", "err", err)
			}
		}
	}
}

func (c *Client) connectOnce(ctx context.Context) error {
	c.mu.Lock()
	tok := c.creds.AccessToken
	c.mu.Unlock()

	wsURL := c.RelayWSURL + "/ws/device"
	conn, resp, err := websocket.Dial(ctx, wsURL, &websocket.DialOptions{
		HTTPHeader: http.Header{"Authorization": []string{"Bearer " + tok}},
	})
	if err != nil {
		if resp != nil && resp.StatusCode == http.StatusUnauthorized && c.Auth != nil {
			if rerr := c.refreshTokens(ctx); rerr == nil {
				c.mu.Lock()
				tok = c.creds.AccessToken
				c.mu.Unlock()
				conn, _, err = websocket.Dial(ctx, wsURL, &websocket.DialOptions{
					HTTPHeader: http.Header{"Authorization": []string{"Bearer " + tok}},
				})
			}
		}
	}
	if err != nil {
		return err
	}
	conn.SetReadLimit(128 * 1024)

	defer func() {
		c.mu.Lock()
		if c.conn == conn {
			c.conn = nil
		}
		c.sessions = make(map[string]*noise.Session)
		c.mu.Unlock()
		_ = conn.CloseNow()
	}()

	hsBytes, _ := json.Marshal(relayhub.L1Handshake{
		DeviceID:        c.DeviceID,
		Kind:            "bridge",
		ProtocolVersion: 1,
	})
	if err := conn.Write(ctx, websocket.MessageText, hsBytes); err != nil {
		return err
	}
	typ, ackRaw, err := conn.Read(ctx)
	if err != nil {
		return err
	}
	if typ != websocket.MessageText {
		return errors.New("expected L1 JSON ack")
	}
	var ack relayhub.L1HandshakeAck
	if err := json.Unmarshal(ackRaw, &ack); err != nil || !ack.OK {
		return errors.New("invalid L1 ack")
	}

	c.mu.Lock()
	c.conn = conn
	c.sessions = make(map[string]*noise.Session)
	onConn := c.onConnected
	c.mu.Unlock()
	// One line per successful tunnel so a "phone shows nothing" report can be lined up against
	// the reconnect history instead of guessing whether the bridge was ever online.
	slog.Info("relay connected", "device", shortDeviceID(c.DeviceID), "relay", c.RelayWSURL)
	if onConn != nil {
		onConn()
	}

	connCtx, connCancel := context.WithCancel(ctx)
	defer connCancel()
	go func() {
		ticker := time.NewTicker(20 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-connCtx.Done():
				return
			case <-ticker.C:
				pctx, cancel := context.WithTimeout(connCtx, 15*time.Second)
				err := conn.Ping(pctx)
				cancel()
				if err != nil {
					_ = conn.CloseNow()
					return
				}
			}
		}
	}()

	for {
		msgTyp, data, err := conn.Read(connCtx)
		if err != nil {
			return err
		}
		if msgTyp == websocket.MessageText {
			c.handleControlText(data)
			continue
		}
		if msgTyp == websocket.MessageBinary {
			c.handleBinary(connCtx, data)
		}
	}
}

func (c *Client) handleControlText(raw []byte) {
	var msg struct {
		Event      string `json:"event"`
		Error      string `json:"error"`
		DeviceID   string `json:"device_id"`
		ToDeviceID string `json:"to_device_id"`
		Online     bool   `json:"online"`
	}
	if err := json.Unmarshal(raw, &msg); err != nil {
		return
	}
	if msg.Event == "updated" && !msg.Online && msg.DeviceID != "" {
		c.dropPeer(msg.DeviceID)
	}
	if msg.Error == "peer_offline" && msg.ToDeviceID != "" {
		c.dropPeer(msg.ToDeviceID)
	}
}

func (c *Client) dropPeer(peerID string) {
	c.mu.Lock()
	delete(c.sessions, peerID)
	c.mu.Unlock()
	if c.OnPeerOffline != nil {
		c.OnPeerOffline(peerID)
	}
}

func (c *Client) handleBinary(ctx context.Context, data []byte) {
	if len(data) < 17 {
		return
	}
	peerUUID, err := uuid.FromBytes(data[:16])
	if err != nil {
		return
	}
	peerID := peerUUID.String()
	pkt := data[16:]

	switch pkt[0] {
	case noise.PacketXXpsk3:
		c.handleXXpsk3(ctx, peerID, pkt)
	case noise.PacketKK:
		c.handleKK(ctx, peerID, pkt)
	case noise.PacketTransport:
		c.handleTransport(ctx, peerID, pkt)
	}
}

func (c *Client) handleXXpsk3(ctx context.Context, peerID string, pkt []byte) {
	c.mu.Lock()
	sess := c.sessions[peerID]
	if sess == nil || sess.PacketType() != noise.PacketXXpsk3 {
		if len(c.pendingPSK) != 32 || time.Now().After(c.pendingExp) {
			c.mu.Unlock()
			c.audit("xxpsk3_rejected", peerID, false, "no active enroll psk")
			return
		}
		var err error
		sess, err = noise.NewXXpsk3(false, c.StaticKey, c.pendingPSK, nil)
		if err != nil {
			c.mu.Unlock()
			return
		}
		c.sessions[peerID] = sess
	}
	c.mu.Unlock()

	if _, done, err := sess.ReadHandshake(pkt); err != nil {
		c.mu.Lock()
		delete(c.sessions, peerID)
		c.mu.Unlock()
		c.audit("xxpsk3_failed", peerID, false, err.Error())
		return
	} else if !done {
		reply, done2, err := sess.WriteHandshake(nil)
		if err != nil {
			c.mu.Lock()
			delete(c.sessions, peerID)
			c.mu.Unlock()
			return
		}
		_ = c.writePeerBinary(ctx, peerID, reply)
		if done2 {
			c.finalizeXX(peerID, sess)
		}
		return
	}
	c.finalizeXX(peerID, sess)
}

func (c *Client) finalizeXX(peerID string, sess *noise.Session) {
	remotePub := sess.RemoteStatic()
	if len(remotePub) == 32 && c.Peers != nil {
		_ = c.Peers.Pin(peerID, remotePub)
	}
	c.ClearEnrollPSK()
	c.audit("xxpsk3_paired", peerID, true, base64.StdEncoding.EncodeToString(remotePub))
}

func (c *Client) handleKK(ctx context.Context, peerID string, pkt []byte) {
	if c.Peers == nil {
		return
	}
	pinnedPub, ok := c.Peers.Get(peerID)
	if !ok {
		c.audit("kk_unpinned", peerID, false, "peer not pinned")
		return
	}
	sess, err := noise.NewKK(false, c.StaticKey, pinnedPub, nil)
	if err != nil {
		return
	}
	if _, _, err := sess.ReadHandshake(pkt); err != nil {
		c.audit("pin_mismatch", peerID, false, err.Error())
		return
	}
	if err := c.Peers.Verify(peerID, sess.RemoteStatic()); err != nil {
		c.audit("pin_mismatch", peerID, false, err.Error())
		return
	}
	reply, done, err := sess.WriteHandshake(nil)
	if err != nil || !done {
		return
	}
	c.mu.Lock()
	c.sessions[peerID] = sess
	c.mu.Unlock()
	_ = c.writePeerBinary(ctx, peerID, reply)
	c.audit("kk_connected", peerID, true, "")
}

func (c *Client) handleTransport(ctx context.Context, peerID string, pkt []byte) {
	c.mu.Lock()
	sess := c.sessions[peerID]
	c.mu.Unlock()
	if sess == nil || !sess.IsReady() {
		return
	}
	frameBytes, complete, err := sess.DecryptChunk(pkt)
	if err != nil {
		// Noise transport is an ordered AEAD stream: one lost/corrupted ciphertext
		// permanently desynchronizes the nonce counter, so every subsequent frame
		// would fail too. Drop the session and tear down the relay connection;
		// the reconnect path re-handshakes fresh Noise keys with the peer.
		c.mu.Lock()
		delete(c.sessions, peerID)
		conn := c.conn
		c.mu.Unlock()
		c.audit("noise_desync", peerID, false, err.Error())
		slog.Warn("noise transport desynchronized, reconnecting", "peer", peerID, "err", err)
		if conn != nil {
			_ = conn.Close(websocket.StatusGoingAway, "noise desync")
		}
		return
	}
	if !complete {
		return
	}
	var frame sidekickv1.Frame
	if err := UnmarshalFrameWire(frameBytes, &frame); err != nil {
		return
	}
	// V2 only. A V1 peer cannot stamp chat identity fields, and the bridge refuses
	// to serve it anyway (see chatIdentityCap), so accepting V1 frames here would
	// only let a stale client burn requests against a bridge that rejects them.
	if frame.Version != sidekickv1.ProtocolVersion_PROTOCOL_VERSION_2 {
		slog.Warn("ignoring unsupported frame version", "version", frame.Version, "peer", peerID)
		return
	}
	if c.OnFrame != nil {
		c.OnFrame(ctx, peerID, &frame)
	}
}

// SendFrame marshals, chunks, and sends frame to peerID over the WSS connection.
// Chunk encryption and socket writes happen per-chunk under writeMu so nonce
// allocation order always equals wire order while allowing high-priority
// single-chunk frames (input, acks, drafts) to preempt multi-chunk bulk frames.
func (c *Client) SendFrame(ctx context.Context, peerID string, frame *sidekickv1.Frame) error {
	raw, err := MarshalFrameWire(frame)
	if err != nil {
		return err
	}
	c.mu.Lock()
	sess := c.sessions[peerID]
	c.mu.Unlock()
	if sess == nil || !sess.IsReady() {
		return noise.ErrHandshakeIncomplete
	}
	chunks, err := sess.ChunkFrame(raw)
	if err != nil {
		return err
	}
	highPrio := len(chunks) <= 1
	for i, ch := range chunks {
		if !highPrio && i > 0 && c.highPrioWaiters.Load() > 0 {
			goruntime.Gosched()
			time.Sleep(time.Millisecond)
		}
		if highPrio {
			c.highPrioWaiters.Add(1)
		}
		c.writeMu.Lock()
		if highPrio {
			c.highPrioWaiters.Add(-1)
		}
		pkt, encErr := sess.EncryptChunk(ch)
		if encErr != nil {
			c.writeMu.Unlock()
			return encErr
		}
		writeErr := c.writePeerBinaryLocked(ctx, peerID, pkt)
		c.writeMu.Unlock()
		if writeErr != nil {
			// Ciphertext consumed a sendCS nonce without reaching the peer cleanly:
			// tear down the Noise session & connection so both ends re-handshake.
			c.mu.Lock()
			delete(c.sessions, peerID)
			conn := c.conn
			c.mu.Unlock()
			c.audit("noise_desync", peerID, false, "chunk write failure")
			if conn != nil {
				_ = conn.Close(websocket.StatusGoingAway, "noise partial write")
			}
			return writeErr
		}
	}
	return nil
}

// SendPushNotify sends a coarse, transcript-free wake-up control message to the
// relay so offline phones configured with UnifiedPush/ntfy can be notified.
func (c *Client) SendPushNotify(ctx context.Context, kind, sessionID, tool string) error {
	payload, err := json.Marshal(map[string]string{
		"type": "push_notify",
		"kind": kind,
		"sid":  sessionID,
		"tool": tool,
	})
	if err != nil {
		return err
	}
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	c.mu.Lock()
	conn := c.conn
	c.mu.Unlock()
	if conn == nil {
		return nil
	}
	wctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	return conn.Write(wctx, websocket.MessageText, payload)
}

// writePeerBinary writes one framed L2 packet to peerID, taking writeMu so it
// stays ordered with respect to transport chunks (used for handshake replies).
func (c *Client) writePeerBinary(ctx context.Context, peerID string, payload []byte) error {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	return c.writePeerBinaryLocked(ctx, peerID, payload)
}

// writePeerBinaryLocked writes one framed L2 packet; caller must hold writeMu.
func (c *Client) writePeerBinaryLocked(ctx context.Context, peerID string, payload []byte) error {
	c.mu.Lock()
	conn := c.conn
	c.mu.Unlock()
	if c.writeConnFn != nil {
		return c.writeConnFn(ctx, conn, peerID, payload)
	}
	if conn == nil {
		return errors.New("relay not connected")
	}
	peerUUID, err := uuid.Parse(peerID)
	if err != nil {
		return err
	}
	msg := make([]byte, 16+len(payload))
	copy(msg[:16], peerUUID[:])
	copy(msg[16:], payload)
	wctx, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	return conn.Write(wctx, websocket.MessageBinary, msg)
}

func (c *Client) audit(action, peerID string, allowed bool, detail string) {
	if c.Audit == nil {
		return
	}
	_ = c.Audit.Append(audit.Record{
		DeviceID: peerID,
		Action:   action,
		Allowed:  allowed,
		Reason:   detail,
	})
}

// shortDeviceID keeps log lines readable; the full device id is a long opaque string.
func shortDeviceID(id string) string {
	if len(id) <= 8 {
		return id
	}
	return id[:8]
}
