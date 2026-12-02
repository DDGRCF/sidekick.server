package relayhub

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/auth"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/store"
	"github.com/coder/websocket"
	"github.com/google/uuid"
)

func setupTestRelay(t *testing.T) (*auth.Server, *Hub, *store.Store, *httptest.Server) {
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
	priv, err := auth.LoadOrCreateEd25519Key(filepath.Join(t.TempDir(), "jwt.pem"))
	if err != nil {
		t.Fatal(err)
	}
	cfg := config.DefaultRelayConfig()
	srv := auth.NewServer(cfg, st, priv)
	hub := New(st)
	srv.WSHandler = hub.ServeGin
	srv.OnDeviceRevoked = hub.RevokeDevice
	srv.IsDeviceOnline = hub.IsOnline

	ts := httptest.NewServer(srv.Router())
	t.Cleanup(ts.Close)
	return srv, hub, st, ts
}

func dialWS(t *testing.T, baseURL, token, devID, kind string) *websocket.Conn {
	t.Helper()
	wsURL := "ws" + strings.TrimPrefix(baseURL, "http") + "/ws/device"
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	conn, _, err := websocket.Dial(ctx, wsURL, &websocket.DialOptions{
		HTTPHeader: http.Header{"Authorization": []string{"Bearer " + token}},
	})
	if err != nil {
		t.Fatalf("dialWS failed: %v", err)
	}
	hs, _ := json.Marshal(L1Handshake{DeviceID: devID, Kind: kind, ProtocolVersion: 1})
	if err := conn.Write(ctx, websocket.MessageText, hs); err != nil {
		t.Fatal(err)
	}
	typ, ackRaw, err := conn.Read(ctx)
	if err != nil || typ != websocket.MessageText {
		t.Fatalf("ack read failed: typ=%v err=%v", typ, err)
	}
	var ack L1HandshakeAck
	if err := json.Unmarshal(ackRaw, &ack); err != nil || !ack.OK {
		t.Fatalf("bad ack: %s", string(ackRaw))
	}
	return conn
}

func TestRelayHubRoutingOfflineForbiddenAndRevoke(t *testing.T) {
	srv, _, st, ts := setupTestRelay(t)
	ctx := context.Background()

	u1, err := st.UpsertGitHubUser(ctx, uuid.NewString(), 1, "alice", "Alice", "")
	if err != nil {
		t.Fatal(err)
	}
	u2, err := st.UpsertGitHubUser(ctx, uuid.NewString(), 2, "bob", "Bob", "")
	if err != nil {
		t.Fatal(err)
	}

	bID := uuid.NewString()
	pID := uuid.NewString()
	p2ID := uuid.NewString()
	_, _ = st.CreateDevice(ctx, store.Device{ID: bID, UserID: u1.ID, Kind: "bridge", Name: "b1", Pubkey: "pkb"})
	_, _ = st.CreateDevice(ctx, store.Device{ID: pID, UserID: u1.ID, Kind: "phone", Name: "p1", Pubkey: "pkp"})
	_, _ = st.CreateDevice(ctx, store.Device{ID: p2ID, UserID: u2.ID, Kind: "phone", Name: "p2", Pubkey: "pkp2"})

	bTok, _, _ := auth.IssueAccessToken(srv.PrivKey, u1.ID, bID, time.Hour)
	pTok, _, _ := auth.IssueAccessToken(srv.PrivKey, u1.ID, pID, time.Hour)

	pConn := dialWS(t, ts.URL, pTok, pID, "phone")
	defer func() {
		_ = pConn.CloseNow()
	}()

	// Target bridge offline -> peer_offline text JSON.
	bUUID := uuid.MustParse(bID)
	pkt := append(append([]byte(nil), bUUID[:]...), []byte("ciphertext")...)
	if err := pConn.Write(ctx, websocket.MessageBinary, pkt); err != nil {
		t.Fatal(err)
	}
	typ, respRaw, err := pConn.Read(ctx)
	if err != nil || typ != websocket.MessageText || !strings.Contains(string(respRaw), "peer_offline") {
		t.Fatalf("expected peer_offline, got typ=%v raw=%q err=%v", typ, string(respRaw), err)
	}

	// Connect bridge -> pConn gets online notification, then binary routing succeeds.
	bConn := dialWS(t, ts.URL, bTok, bID, "bridge")
	defer func() {
		_ = bConn.CloseNow()
	}()
	// Drain online notification on pConn.
	_, noteRaw, err := pConn.Read(ctx)
	if err != nil || !strings.Contains(string(noteRaw), `"online":true`) {
		t.Fatalf("expected online notification, got %q err=%v", string(noteRaw), err)
	}

	if err := pConn.Write(ctx, websocket.MessageBinary, pkt); err != nil {
		t.Fatal(err)
	}
	bTyp, fwd, err := bConn.Read(ctx)
	if err != nil || bTyp != websocket.MessageBinary {
		t.Fatalf("bridge read failed: typ=%v err=%v", bTyp, err)
	}
	gotFrom, _ := uuid.FromBytes(fwd[:16])
	if gotFrom.String() != pID || string(fwd[16:]) != "ciphertext" {
		t.Fatalf("unexpected forwarded frame: from=%s payload=%q", gotFrom, string(fwd[16:]))
	}

	// Revoking phone closes pConn with 4401.
	srv.OnDeviceRevoked(pID)
	_, _, rerr := pConn.Read(ctx)
	if websocket.CloseStatus(rerr) != CloseCodeRevoked {
		t.Fatalf("expected close code 4401, got %v (err=%v)", websocket.CloseStatus(rerr), rerr)
	}

	// Cross-user target triggers 4404 close.
	p2UUID := uuid.MustParse(p2ID)
	badPkt := append(append([]byte(nil), p2UUID[:]...), []byte("x")...)
	if err := bConn.Write(ctx, websocket.MessageBinary, badPkt); err != nil {
		t.Fatal(err)
	}
	for {
		_, _, berr := bConn.Read(ctx)
		if berr != nil {
			if websocket.CloseStatus(berr) != CloseCodeForbiddenRoute {
				t.Fatalf("expected close code 4404, got %v (err=%v)", websocket.CloseStatus(berr), berr)
			}
			break
		}
	}
}

func TestRelayHubPingTimeout(t *testing.T) {
	srv, hub, st, ts := setupTestRelay(t)
	hub.PingInterval = 40 * time.Millisecond
	hub.PongTimeout = 40 * time.Millisecond

	ctx := context.Background()
	u1, _ := st.UpsertGitHubUser(ctx, uuid.NewString(), 10, "pinger", "Pinger", "")
	bID := uuid.NewString()
	_, _ = st.CreateDevice(ctx, store.Device{ID: bID, UserID: u1.ID, Kind: "bridge", Name: "b1", Pubkey: "pkb"})
	bTok, _, _ := auth.IssueAccessToken(srv.PrivKey, u1.ID, bID, time.Hour)

	conn := dialWS(t, ts.URL, bTok, bID, "bridge")
	defer func() {
		_ = conn.CloseNow()
	}()

	// Do not pump conn.Read immediately; wait briefly so server ping times out and closes.
	time.Sleep(150 * time.Millisecond)
	_, _, err := conn.Read(ctx)
	if err == nil {
		t.Fatal("expected ping timeout disconnect")
	}
}

func TestRelayHubL1PingPong(t *testing.T) {
	srv, _, st, ts := setupTestRelay(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	u1, _ := st.UpsertGitHubUser(ctx, uuid.NewString(), 11, "l1ping", "L1Ping", "")
	pID := uuid.NewString()
	_, _ = st.CreateDevice(ctx, store.Device{ID: pID, UserID: u1.ID, Kind: "phone", Name: "p1", Pubkey: "pkp"})
	pTok, _, _ := auth.IssueAccessToken(srv.PrivKey, u1.ID, pID, time.Hour)

	conn := dialWS(t, ts.URL, pTok, pID, "phone")
	defer func() {
		_ = conn.CloseNow()
	}()

	if err := conn.Write(ctx, websocket.MessageText, []byte(`{"ping":true}`)); err != nil {
		t.Fatal(err)
	}
	typ, raw, err := conn.Read(ctx)
	if err != nil || typ != websocket.MessageText || !strings.Contains(string(raw), `"pong":true`) {
		t.Fatalf("expected pong json reply, got typ=%v raw=%q err=%v", typ, string(raw), err)
	}
}
