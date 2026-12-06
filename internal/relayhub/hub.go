// Package relayhub implements the relay's WSS /ws/device routing hub.
// It inspects only the L1 JSON handshake and the 16-byte destination UUID prefix
// on binary frames, forwarding encrypted Noise payloads verbatim.
package relayhub

import (
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"sync"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/auth"
	"github.com/DDGRCF/sidekick.server/internal/push"
	"github.com/DDGRCF/sidekick.server/internal/store"
	"github.com/coder/websocket"
	"github.com/gin-gonic/gin"
	"github.com/google/uuid"
)

const (
	// CloseCodeRevoked is sent when a device is revoked while connected.
	CloseCodeRevoked websocket.StatusCode = 4401
	// CloseCodeForbiddenRoute is sent when routing to an unauthorized/invalid peer.
	CloseCodeForbiddenRoute websocket.StatusCode = 4404
	// CloseCodeBackpressure is sent when a consumer is too slow and the relay
	// must close the connection rather than drop ordered Noise ciphertext.
	CloseCodeBackpressure websocket.StatusCode = 4429
)

// L1Handshake is the client->relay initial JSON frame on /ws/device.
type L1Handshake struct {
	DeviceID        string `json:"device_id"`
	Kind            string `json:"kind"`
	ProtocolVersion int    `json:"protocol_version"`
}

// PairedDevice describes an online/offline peer device returned in L1 response.
type PairedDevice struct {
	ID     string `json:"id"`
	Kind   string `json:"kind"`
	Name   string `json:"name"`
	Pubkey string `json:"pubkey"`
	Online bool   `json:"online"`
}

// L1HandshakeAck is the relay->client JSON response after L1 handshake.
type L1HandshakeAck struct {
	OK            bool           `json:"ok"`
	PairedDevices []PairedDevice `json:"paired_devices"`
}

type peerConn struct {
	deviceID   string
	deviceUUID [16]byte
	userID     string
	kind       string
	conn       *websocket.Conn
	sendCh     chan outMsg
	cancel     context.CancelFunc
}

type outMsg struct {
	typ  websocket.MessageType
	data []byte
}

// Hub manages active /ws/device WebSocket connections and forwards L2 ciphertext frames.
type Hub struct {
	Store        *store.Store
	PushSender   *push.Sender
	PingInterval time.Duration
	PongTimeout  time.Duration

	mu    sync.RWMutex
	conns map[string]*peerConn
}

// New constructs a Hub with 20s ping / 25s pong defaults for mobile tolerance.
func New(st *store.Store) *Hub {
	return &Hub{
		Store:        st,
		PingInterval: 20 * time.Second,
		PongTimeout:  25 * time.Second,
		conns:        make(map[string]*peerConn),
	}
}

// onlineCount reports how many device sockets the hub holds right now.
func (h *Hub) onlineCount() int {
	h.mu.Lock()
	defer h.mu.Unlock()
	return len(h.conns)
}

// IsOnline reports whether deviceID currently has an active WSS connection.
func (h *Hub) IsOnline(deviceID string) bool {
	h.mu.RLock()
	defer h.mu.RUnlock()
	_, ok := h.conns[deviceID]
	return ok
}

// RevokeDevice closes any active connection for deviceID with code 4401 and notifies peers.
func (h *Hub) RevokeDevice(deviceID string) {
	h.mu.Lock()
	pc, ok := h.conns[deviceID]
	if ok {
		delete(h.conns, deviceID)
	}
	h.mu.Unlock()
	if ok {
		_ = pc.conn.Close(CloseCodeRevoked, "device revoked")
		pc.cancel()
		h.broadcastStatus(pc.userID, pc.deviceID, pc.kind, false)
	}
}

// ServeGin is the Gin handler for GET /ws/device (expected behind authn middleware).
func (h *Hub) ServeGin(c *gin.Context) {
	claimsVal, ok := c.Get("auth_claims")
	if !ok {
		c.AbortWithStatusJSON(http.StatusUnauthorized, gin.H{"error": gin.H{"code": "unauthorized", "message": "missing auth claims"}})
		return
	}
	claims := claimsVal.(*auth.Claims)
	if claims.DeviceID == "" {
		c.AbortWithStatusJSON(http.StatusForbidden, gin.H{"error": gin.H{"code": "device_required", "message": "jwt missing device_id"}})
		return
	}
	ctx := c.Request.Context()
	dev, err := h.Store.GetDevice(ctx, claims.DeviceID)
	if err != nil || dev.RevokedAt != nil || dev.UserID != claims.Subject {
		c.AbortWithStatusJSON(http.StatusUnauthorized, gin.H{"error": gin.H{"code": "device_revoked", "message": "device invalid or revoked"}})
		return
	}

	wsConn, err := websocket.Accept(c.Writer, c.Request, &websocket.AcceptOptions{
		InsecureSkipVerify: true, // TLS & origin handled by reverse proxy/Caddy
	})
	if err != nil {
		return
	}
	wsConn.SetReadLimit(128 * 1024)

	connCtx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// L1 JSON handshake.
	hsCtx, hsCancel := context.WithTimeout(connCtx, 10*time.Second)
	typ, hsRaw, err := wsConn.Read(hsCtx)
	hsCancel()
	if err != nil || typ != websocket.MessageText {
		slog.Warn("ws handshake failed", "device", dev.ID, "kind", dev.Kind, "err", err)
		_ = wsConn.Close(websocket.StatusPolicyViolation, "expected L1 JSON handshake")
		return
	}
	var hs L1Handshake
	if err := json.Unmarshal(hsRaw, &hs); err != nil || hs.DeviceID != dev.ID || hs.Kind != dev.Kind || hs.ProtocolVersion != 1 {
		slog.Warn("ws handshake rejected",
			"device", dev.ID,
			"kind", dev.Kind,
			"claimed_device", hs.DeviceID,
			"claimed_kind", hs.Kind,
			"version", hs.ProtocolVersion,
			"err", err,
		)
		_ = wsConn.Close(websocket.StatusPolicyViolation, "invalid L1 handshake")
		return
	}

	devUUID, err := uuid.Parse(dev.ID)
	if err != nil {
		_ = wsConn.Close(websocket.StatusInternalError, "invalid device uuid")
		return
	}
	pc := &peerConn{
		deviceID:   dev.ID,
		deviceUUID: devUUID,
		userID:     dev.UserID,
		kind:       dev.Kind,
		conn:       wsConn,
		sendCh:     make(chan outMsg, 512),
		cancel:     cancel,
	}

	// Send L1 ack before registering in h.conns so peer binary frames cannot beat L1 JSON ack on the wire.
	paired, err := h.pairedDevices(context.Background(), dev.UserID, dev.Kind)
	if err != nil {
		_ = wsConn.Close(websocket.StatusInternalError, "failed to load devices")
		return
	}
	ackBytes, _ := json.Marshal(L1HandshakeAck{OK: true, PairedDevices: paired})
	pc.send(outMsg{typ: websocket.MessageText, data: ackBytes})

	// Replace any stale connection for the same deviceID without closing under lock.
	h.mu.Lock()
	old := h.conns[dev.ID]
	h.conns[dev.ID] = pc
	h.mu.Unlock()
	if old != nil {
		old.cancel()
		go func(c *websocket.Conn) {
			_ = c.Close(websocket.StatusNormalClosure, "replaced")
		}(old.conn)
	}
	_ = h.Store.TouchDevice(context.Background(), dev.ID)

	defer func() {
		h.mu.Lock()
		removed := false
		if cur, ok := h.conns[dev.ID]; ok && cur == pc {
			delete(h.conns, dev.ID)
			removed = true
		}
		h.mu.Unlock()
		_ = wsConn.CloseNow()
		// Only broadcast offline when this connection was still the registered one.
		// A stale connection replaced by a newer socket must not race ahead and
		// falsely report the device offline after it already reconnected.
		if removed {
			h.broadcastStatus(dev.UserID, dev.ID, dev.Kind, false)
		}
		slog.Info("device disconnected",
			"device", dev.ID,
			"kind", dev.Kind,
			"user_id", dev.UserID,
			"online", h.onlineCount(),
		)
	}()

	slog.Info("device connected",
		"device", dev.ID,
		"kind", dev.Kind,
		"user_id", dev.UserID,
		"ip", c.ClientIP(),
		"peers", len(paired),
		"online", h.onlineCount(),
	)

	// Notify online complementary peers that we came online.
	h.broadcastStatus(dev.UserID, dev.ID, dev.Kind, true)

	writeDone := make(chan struct{})
	pingDone := make(chan struct{})
	go func() {
		defer close(writeDone)
		h.writeLoop(connCtx, pc)
	}()
	go func() {
		defer close(pingDone)
		h.pingLoop(connCtx, pc)
	}()

	// Reader / router loop.
	for {
		msgTyp, data, err := wsConn.Read(connCtx)
		if err != nil {
			if connCtx.Err() == nil {
				slog.Info("device connection read ended", "device", dev.ID, "kind", dev.Kind, "err", err)
			}
			cancel()
			<-writeDone
			<-pingDone
			return
		}
		if msgTyp == websocket.MessageText {
			var ctrl struct {
				Ping bool   `json:"ping"`
				Type string `json:"type"`
				Kind string `json:"kind"`
				SID  string `json:"sid"`
				Tool string `json:"tool"`
			}
			if json.Unmarshal(data, &ctrl) == nil {
				if ctrl.Ping {
					pc.send(outMsg{typ: websocket.MessageText, data: []byte(`{"pong":true}`)})
				} else if ctrl.Type == "push_notify" && dev.Kind == "bridge" {
					h.dispatchOfflinePush(dev, ctrl.Kind, ctrl.SID, ctrl.Tool)
				}
			}
			continue
		}
		if msgTyp != websocket.MessageBinary {
			continue
		}
		if err := h.routeBinary(connCtx, pc, data); err != nil {
			var codeErr *closeErr
			if errors.As(err, &codeErr) {
				_ = wsConn.Close(codeErr.code, codeErr.msg)
			} else {
				_ = wsConn.Close(CloseCodeForbiddenRoute, err.Error())
			}
			slog.Warn("closing unauthorized route", "device", dev.ID, "kind", dev.Kind, "err", err)
			cancel()
			<-writeDone
			<-pingDone
			return
		}
	}
}

type closeErr struct {
	code websocket.StatusCode
	msg  string
}

func (e *closeErr) Error() string { return e.msg }

func (pc *peerConn) send(m outMsg) {
	select {
	case pc.sendCh <- m:
	default:
		// Never drop frames silently: Noise transport ciphertext is an ordered
		// AEAD stream, so losing even one frame permanently desynchronizes both
		// ends (receiver nonce no longer matches sender nonce). A consumer that
		// is 256 frames behind is effectively dead anyway; close the connection
		// so both peers reconnect and re-handshake fresh Noise keys instead of
		// streaming undecryptable ciphertext into a zombie session.
		slog.Warn("closing slow consumer connection", "device", pc.deviceID, "kind", pc.kind)
		pc.cancel()
		go func(c *websocket.Conn) {
			_ = c.Close(CloseCodeBackpressure, "slow consumer")
		}(pc.conn)
	}
}

func (h *Hub) writeLoop(ctx context.Context, pc *peerConn) {
	for {
		select {
		case <-ctx.Done():
			return
		case msg := <-pc.sendCh:
			wctx, cancel := context.WithTimeout(ctx, 10*time.Second)
			err := pc.conn.Write(wctx, msg.typ, msg.data)
			cancel()
			if err != nil {
				if ctx.Err() == nil {
					slog.Info("device connection write ended", "device", pc.deviceID, "kind", pc.kind, "err", err)
				}
				pc.cancel()
				return
			}
		}
	}
}

func (h *Hub) pingLoop(ctx context.Context, pc *peerConn) {
	pingInterval := h.PingInterval
	if pingInterval <= 0 {
		pingInterval = 20 * time.Second
	}
	pongTimeout := h.PongTimeout
	if pongTimeout <= 0 {
		pongTimeout = 25 * time.Second
	}
	ticker := time.NewTicker(pingInterval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			pctx, cancel := context.WithTimeout(ctx, pongTimeout)
			err := pc.conn.Ping(pctx)
			cancel()
			if err != nil {
				if ctx.Err() == nil {
					slog.Warn("device ping failed", "device", pc.deviceID, "kind", pc.kind, "err", err)
				}
				_ = pc.conn.CloseNow()
				pc.cancel()
				return
			}
		}
	}
}

func (h *Hub) pairedDevices(ctx context.Context, userID, myKind string) ([]PairedDevice, error) {
	devs, err := h.Store.ListDevicesByUser(ctx, userID)
	if err != nil {
		return nil, err
	}
	var out []PairedDevice
	for _, d := range devs {
		if d.Kind == myKind {
			continue
		}
		out = append(out, PairedDevice{
			ID:     d.ID,
			Kind:   d.Kind,
			Name:   d.Name,
			Pubkey: d.Pubkey,
			Online: h.IsOnline(d.ID),
		})
	}
	return out, nil
}

func (h *Hub) broadcastStatus(userID, deviceID, kind string, online bool) {
	payload, _ := json.Marshal(map[string]any{
		"event":     "updated",
		"device_id": deviceID,
		"kind":      kind,
		"online":    online,
	})
	h.mu.RLock()
	defer h.mu.RUnlock()
	for _, pc := range h.conns {
		if pc.userID == userID && pc.kind != kind && pc.deviceID != deviceID {
			pc.send(outMsg{typ: websocket.MessageText, data: payload})
		}
	}
}

func (h *Hub) routeBinary(ctx context.Context, sender *peerConn, data []byte) error {
	if len(data) < 17 {
		return &closeErr{code: CloseCodeForbiddenRoute, msg: "missing 16B destination device id"}
	}
	targetUUID, err := uuid.FromBytes(data[:16])
	if err != nil {
		return &closeErr{code: CloseCodeForbiddenRoute, msg: "invalid target uuid"}
	}
	targetID := targetUUID.String()

	h.mu.RLock()
	targetConn, online := h.conns[targetID]
	h.mu.RUnlock()
	if online {
		// Online target connections are already verified and synchronously evicted on RevokeDevice/DisableUser,
		// so forward directly without hitting the single-connection SQLite store per chunk.
		if targetConn.userID != sender.userID || targetConn.kind == sender.kind {
			return &closeErr{code: CloseCodeForbiddenRoute, msg: "unauthorized target device"}
		}
		fwd := make([]byte, len(data))
		copy(fwd[:16], sender.deviceUUID[:])
		copy(fwd[16:], data[16:])
		targetConn.send(outMsg{typ: websocket.MessageBinary, data: fwd})
		return nil
	}

	targetDev, err := h.Store.GetDevice(ctx, targetID)
	if err != nil || targetDev.RevokedAt != nil || targetDev.UserID != sender.userID || targetDev.Kind == sender.kind {
		return &closeErr{code: CloseCodeForbiddenRoute, msg: "unauthorized target device"}
	}
	errBytes, _ := json.Marshal(map[string]string{
		"error":        "peer_offline",
		"to_device_id": targetID,
	})
	sender.send(outMsg{typ: websocket.MessageText, data: errBytes})
	return nil
}

func (h *Hub) dispatchOfflinePush(bridgeDev store.Device, rawKind, sid, tool string) {
	if h == nil || h.PushSender == nil || h.Store == nil {
		return
	}
	kind, ok := push.NormalizeEventKind(rawKind)
	if !ok {
		return
	}
	note := push.Notification{
		Version:    1,
		Kind:       kind,
		BridgeID:   bridgeDev.ID,
		BridgeName: bridgeDev.Name,
		SessionID:  sid,
		Tool:       tool,
		Timestamp:  time.Now().UnixMilli(),
	}
	go func() {
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		targets, err := h.Store.ListPushTargetsForUser(ctx, bridgeDev.UserID)
		if err != nil {
			slog.Warn("list offline push targets failed", "bridge", bridgeDev.ID, "err", err)
			return
		}
		for _, phone := range targets {
			if h.IsOnline(phone.ID) {
				continue
			}
			if err := h.PushSender.Send(ctx, phone.ID, phone.PushEndpoint, phone.PushKind, note); err != nil {
				slog.Warn("offline push delivery failed", "phone", phone.ID, "kind", phone.PushKind, "err", err)
			}
		}
	}()
}
