package e2etest

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"image"
	"image/color"
	"image/png"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/audit"
	"github.com/DDGRCF/sidekick.server/internal/auth"
	"github.com/DDGRCF/sidekick.server/internal/bridge"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/history"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/noise"
	"github.com/DDGRCF/sidekick.server/internal/relayclient"
	"github.com/DDGRCF/sidekick.server/internal/relayhub"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/store"
	"github.com/coder/websocket"
	"github.com/google/uuid"
)

type simMux struct {
	mu      sync.Mutex
	screen  string
	inputs  []string
	keys    []sidekickv1.Key
	session mux.Session
}

func (m *simMux) Name() string { return "tmux" }
func (m *simMux) List(_ context.Context) ([]mux.Session, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.session.ID == "" {
		return nil, nil
	}
	return []mux.Session{m.session}, nil
}
func (m *simMux) Start(_ context.Context, spec mux.StartSpec) (mux.Session, error) {
	return mux.Session{ID: spec.SID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX}, nil
}
func (m *simMux) Capture(_ context.Context, id string, _ int) (mux.ScreenCapture, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.session.ID != id {
		return mux.ScreenCapture{}, mux.ErrNotFound
	}
	return mux.ScreenCapture{ANSI: []byte(m.screen), Cols: 80, Rows: 24}, nil
}
func (m *simMux) Input(_ context.Context, id, text string, submit, _ bool) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.session.ID != id {
		return mux.ErrNotFound
	}
	m.inputs = append(m.inputs, text)
	m.screen += "\n> " + text
	if submit {
		m.screen += " [submitted]"
	}
	return nil
}
func (m *simMux) Keys(_ context.Context, id string, keys []sidekickv1.Key) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.session.ID != id {
		return mux.ErrNotFound
	}
	m.keys = append(m.keys, keys...)
	return nil
}
func (m *simMux) Stop(_ context.Context, _ string) error { return nil }

type fakePhone struct {
	id         string
	token      string
	wsBaseURL  string
	staticKey  bridge.IdentityKey
	bridgeID   string
	bridgePub  []byte
	conn       *websocket.Conn
	sess       *noise.Session
	framesCh   chan *sidekickv1.Frame
	cancelRead context.CancelFunc
}

func (p *fakePhone) connectXXpsk3(t *testing.T, psk []byte) {
	t.Helper()
	p.connectWithNoise(t, true, psk)
}

func (p *fakePhone) connectKK(t *testing.T) {
	t.Helper()
	p.connectWithNoise(t, false, nil)
}

func (p *fakePhone) connectWithNoise(t *testing.T, useXX bool, psk []byte) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	conn, _, err := websocket.Dial(ctx, p.wsBaseURL+"/ws/device", &websocket.DialOptions{
		HTTPHeader: http.Header{"Authorization": []string{"Bearer " + p.token}},
	})
	if err != nil {
		t.Fatalf("phone dialWS: %v", err)
	}
	hs, _ := json.Marshal(relayhub.L1Handshake{DeviceID: p.id, Kind: "phone", ProtocolVersion: 1})
	if err := conn.Write(ctx, websocket.MessageText, hs); err != nil {
		t.Fatal(err)
	}
	if _, _, err := conn.Read(ctx); err != nil {
		t.Fatal(err)
	}

	dh, err := noise.DHKeyFromPrivate(p.staticKey.Private)
	if err != nil {
		t.Fatal(err)
	}
	var ns *noise.Session
	if useXX {
		ns, err = noise.NewXXpsk3(true, dh, psk, nil)
	} else {
		ns, err = noise.NewKK(true, dh, p.bridgePub, nil)
	}
	if err != nil {
		t.Fatal(err)
	}

	bridgeUUID := uuid.MustParse(p.bridgeID)
	sendBinary := func(pkt []byte) {
		msg := append(append([]byte(nil), bridgeUUID[:]...), pkt...)
		if err := conn.Write(ctx, websocket.MessageBinary, msg); err != nil {
			t.Fatal(err)
		}
	}
	readBinary := func() []byte {
		for {
			typ, data, err := conn.Read(ctx)
			if err != nil {
				t.Fatalf("handshake read: %v", err)
			}
			if typ == websocket.MessageBinary && len(data) > 16 {
				return data[16:]
			}
		}
	}

	m1, done1, err := ns.WriteHandshake(nil)
	if err != nil || done1 {
		t.Fatalf("m1 err=%v done=%v", err, done1)
	}
	sendBinary(m1)

	m2 := readBinary()
	if _, done2, err := ns.ReadHandshake(m2); err != nil {
		t.Fatalf("r2 err=%v", err)
	} else if !done2 && useXX {
		m3, done3, err := ns.WriteHandshake(nil)
		if err != nil || !done3 {
			t.Fatalf("m3 err=%v done=%v", err, done3)
		}
		sendBinary(m3)
	}
	if !ns.IsReady() {
		t.Fatal("phone noise session not ready")
	}
	p.bridgePub = ns.RemoteStatic()
	p.conn = conn
	p.sess = ns
	p.framesCh = make(chan *sidekickv1.Frame, 32)

	rctx, rcancel := context.WithCancel(context.Background())
	p.cancelRead = rcancel
	go func() {
		for {
			typ, data, err := conn.Read(rctx)
			if err != nil {
				return
			}
			if typ != websocket.MessageBinary || len(data) <= 16 {
				continue
			}
			raw, complete, err := ns.DecryptChunk(data[16:])
			if err != nil || !complete {
				continue
			}
			var f sidekickv1.Frame
			if relayclient.UnmarshalFrameWire(raw, &f) == nil {
				p.framesCh <- &f
			}
		}
	}()
}

func (p *fakePhone) close() {
	if p.cancelRead != nil {
		p.cancelRead()
	}
	if p.conn != nil {
		_ = p.conn.CloseNow()
	}
}

func (p *fakePhone) sendFrame(t *testing.T, f *sidekickv1.Frame) {
	t.Helper()
	raw, err := relayclient.MarshalFrameWire(f)
	if err != nil {
		t.Fatal(err)
	}
	pkts, err := p.sess.EncryptFrame(raw)
	if err != nil {
		t.Fatal(err)
	}
	bridgeUUID := uuid.MustParse(p.bridgeID)
	for _, pkt := range pkts {
		msg := append(append([]byte(nil), bridgeUUID[:]...), pkt...)
		if err := p.conn.Write(context.Background(), websocket.MessageBinary, msg); err != nil {
			t.Fatal(err)
		}
	}
}

func (p *fakePhone) waitFrame(t *testing.T, pred func(*sidekickv1.Frame) bool) *sidekickv1.Frame {
	t.Helper()
	// Generous budget: under `go test -race -p 2 ./...` (GOMAXPROCS=2, niced) the
	// in-process relay/bridge can lag far behind; 4s and even 15s budgets flaked
	// the streaming test during deploys. Assertions are unchanged, only the wait.
	deadline := time.After(30 * time.Second)
	for {
		select {
		case f := <-p.framesCh:
			if pred(f) {
				return f
			}
		case <-deadline:
			t.Fatal("timed out waiting for expected L3 frame")
		}
	}
}

func TestFullInProcessE2E(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	// 1. Start in-process relay (auth + WSS hub).
	st, err := store.Open(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = st.Close()
	}()
	if err := st.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	priv, err := auth.LoadOrCreateEd25519Key(filepath.Join(t.TempDir(), "jwt.pem"))
	if err != nil {
		t.Fatal(err)
	}
	relayCfg := config.DefaultRelayConfig()
	authSrv := auth.NewServer(relayCfg, st, priv)
	hub := relayhub.New(st)
	authSrv.WSHandler = hub.ServeGin
	authSrv.OnDeviceRevoked = hub.RevokeDevice
	authSrv.IsDeviceOnline = hub.IsOnline
	ts := httptest.NewServer(authSrv.Router())
	defer ts.Close()
	wsURL := "ws" + strings.TrimPrefix(ts.URL, "http")

	// 2. Provision user + bridge + phone devices via store/tokens.
	user, err := st.UpsertGitHubUser(ctx, uuid.NewString(), 1, "alice", "Alice", "")
	if err != nil {
		t.Fatal(err)
	}

	tmp := t.TempDir()
	bridgeCfgDir := filepath.Join(tmp, "bridge-cfg")
	bridgeIDKey, err := bridge.LoadOrCreateIdentity(filepath.Join(bridgeCfgDir, "identity.key"))
	if err != nil {
		t.Fatal(err)
	}
	phoneIDKey, err := bridge.LoadOrCreateIdentity(filepath.Join(tmp, "phone-identity.key"))
	if err != nil {
		t.Fatal(err)
	}

	bDev, _ := st.CreateDevice(ctx, store.Device{
		ID: uuid.NewString(), UserID: user.ID, Kind: "bridge", Name: "workstation", Pubkey: bridgeIDKey.PubkeyBase64(),
	})
	pDev, _ := st.CreateDevice(ctx, store.Device{
		ID: uuid.NewString(), UserID: user.ID, Kind: "phone", Name: "pixel", Pubkey: phoneIDKey.PubkeyBase64(),
	})
	bTok, _, _ := auth.IssueAccessToken(priv, user.ID, bDev.ID, time.Hour)
	pTok, _, _ := auth.IssueAccessToken(priv, user.ID, pDev.ID, time.Hour)

	// 3. Set up bridge state, history fixture, and simulated mux session.
	wsDir := filepath.Join(tmp, "workspace")
	if err := os.MkdirAll(wsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	codexRoot := filepath.Join(tmp, "codex-sessions")
	if err := os.MkdirAll(codexRoot, 0o755); err != nil {
		t.Fatal(err)
	}
	transcriptPath := filepath.Join(codexRoot, "rollout-conv-1.jsonl")
	initialTranscript := `{"timestamp":"2026-11-23T10:00:00Z","type":"session_meta","payload":{"id":"conv-1","cwd":"` + wsDir + `"}}` + "\n" +
		`{"timestamp":"2026-11-23T10:00:01Z","type":"response_item","payload":{"type":"message","id":"m1","role":"user","content":[{"type":"input_text","text":"hi"}]}}` + "\n"
	if err := os.WriteFile(transcriptPath, []byte(initialTranscript), 0o600); err != nil {
		t.Fatal(err)
	}

	sessionID, _ := sid.SID("codex", wsDir, "abcd1234")
	stateDir := filepath.Join(tmp, "nvim-state")
	if err := os.MkdirAll(stateDir, 0o755); err != nil {
		t.Fatal(err)
	}
	stateJSON, _ := json.Marshal(map[string]any{
		"tool":        "codex",
		"cwd":         wsDir,
		"instance_id": "abcd1234",
		"title":       "E2E Codex",
		"conversation": map[string]any{
			"id":        "conv-1",
			"provider":  "codex",
			"resumable": true,
		},
	})
	if err := os.WriteFile(filepath.Join(stateDir, sessionID+".json"), stateJSON, 0o600); err != nil {
		t.Fatal(err)
	}

	bCfg := config.DefaultBridgeConfig()
	bCfg.Workspaces = []string{wsDir}
	bCfg.StateDir = stateDir
	bCfg.AuditLog = filepath.Join(tmp, "audit.jsonl")
	bCfg.ScreenIdleMs = 50

	svc, err := bridge.NewService(bCfg)
	if err != nil {
		t.Fatal(err)
	}
	sm := &simMux{
		screen: "\x1b[32mcodex ready\x1b[0m",
		session: mux.Session{
			ID:                 sessionID,
			Tool:               "codex",
			InstanceID:         "abcd1234",
			Backend:            sidekickv1.Backend_BACKEND_TMUX,
			LastActivityUnixMs: time.Now().UnixMilli(),
		},
	}
	svc.Tmux = sm
	svc.Zellij = nil
	svc.History = history.NewRegistry(map[string]history.ToolCfg{
		"codex":       {Root: codexRoot},
		"claude":      {Root: filepath.Join(tmp, "empty-claude")},
		"pi":          {Root: filepath.Join(tmp, "empty-pi")},
		"omp":         {Root: filepath.Join(tmp, "empty-omp")},
		"devin":       {Root: filepath.Join(tmp, "empty-devin.db")},
		"antigravity": {Root: filepath.Join(tmp, "empty-antigravity")},
		"grok":        {Root: filepath.Join(tmp, "empty-grok")},
		"opencode":    {Root: filepath.Join(tmp, "empty-opencode.db")},
	})

	peers, _ := noise.LoadPeerStore(filepath.Join(tmp, "peers.json"))
	dhKey, _ := noise.DHKeyFromPrivate(bridgeIDKey.Private)
	rc := relayclient.New(
		wsURL, bDev.ID, bridgeCfgDir, dhKey, peers, audit.New(bCfg.AuditLog), nil,
		bridge.Credentials{AccessToken: bTok}, nil,
	)
	rc.InitialBackoff = 20 * time.Millisecond
	rc.MaxBackoff = 100 * time.Millisecond
	rh := bridge.NewRemoteHandler(svc, "sidekick-bridge/e2e", rc.SendFrame)
	rc.OnFrame = rh.HandleFrame
	rc.OnPeerOffline = rh.DropPeer

	psk, _ := noise.GeneratePSK()
	rc.SetEnrollPSK(psk, time.Minute)

	go func() {
		_ = rc.Run(ctx)
	}()

	// Wait until bridge appears online in relay hub.
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) && !hub.IsOnline(bDev.ID) {
		time.Sleep(20 * time.Millisecond)
	}
	if !hub.IsOnline(bDev.ID) {
		t.Fatal("bridge did not come online")
	}

	// 4. Phone connects via XXpsk3, runs Hello -> ListSessions -> ListHistory -> GetMessages -> Subscribe -> Input -> Keys.
	phone := &fakePhone{
		id:        pDev.ID,
		token:     pTok,
		wsBaseURL: wsURL,
		staticKey: phoneIDKey,
		bridgeID:  bDev.ID,
	}
	phone.connectXXpsk3(t, psk)

	phone.sendFrame(t, &sidekickv1.Frame{Id: 1, Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{Agent: "phone/e2e", Capabilities: []string{"chat_identity_v2"}}}})
	helloResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 1 })
	if helloResp.GetHello() == nil || len(helloResp.GetHello().Workspaces) != 1 {
		t.Fatalf("bad hello response: %+v", helloResp)
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 2, Body: &sidekickv1.Frame_ListSessions{ListSessions: &sidekickv1.ListSessionsRequest{}}})
	sessResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 2 })
	if len(sessResp.GetSessions().GetSessions()) != 1 || sessResp.GetSessions().GetSessions()[0].Id != sessionID {
		t.Fatalf("bad sessions response: %+v", sessResp)
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 3, Body: &sidekickv1.Frame_ListHistory{ListHistory: &sidekickv1.ListHistoryRequest{}}})
	histResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 3 })
	if len(histResp.GetHistory().GetEntries()) != 1 || histResp.GetHistory().GetEntries()[0].SessionId != sessionID {
		t.Fatalf("bad history response: %+v", histResp)
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 4, Body: &sidekickv1.Frame_GetMessages{
		GetMessages: &sidekickv1.GetMessagesRequest{Tool: "codex", ConversationId: "conv-1"},
	}})
	msgResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 4 })
	if len(msgResp.GetMessages_().GetMessages()) != 1 {
		t.Fatalf("bad messages response: %+v", msgResp)
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 5, Body: &sidekickv1.Frame_Subscribe{
		Subscribe: &sidekickv1.SubscribeRequest{
			SessionId: sessionID,
			Streams:   []sidekickv1.Stream{sidekickv1.Stream_STREAM_SCREEN, sidekickv1.Stream_STREAM_MESSAGES},
			AfterSeq:  1,
		},
	}})
	_ = phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 5 && f.GetAck() != nil })
	_ = phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.GetEvent().GetScreen() != nil })

	// Input updates mux screen and emits new Screen event.
	phone.sendFrame(t, &sidekickv1.Frame{Id: 6, Body: &sidekickv1.Frame_Input{
		Input: &sidekickv1.InputRequest{SessionId: sessionID, Text: "hello world", Submit: true},
	}})
	_ = phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 6 && f.GetAck() != nil })
	scrEv := phone.waitFrame(t, func(f *sidekickv1.Frame) bool {
		scr := f.GetEvent().GetScreen()
		return scr != nil && strings.Contains(string(scr.Ansi), "hello world")
	})
	if scrEv.GetEvent().GetScreen().Revision < 2 {
		t.Fatalf("expected revision >= 2, got %d", scrEv.GetEvent().GetScreen().Revision)
	}

	// Appending to transcript emits live Message event with auto-extracted MediaPart.
	outDir := filepath.Join(wsDir, "out")
	_ = os.MkdirAll(outDir, 0o755)
	pngImg := image.NewRGBA(image.Rect(0, 0, 120, 80))
	for y := 0; y < 80; y++ {
		for x := 0; x < 120; x++ {
			pngImg.SetRGBA(x, y, color.RGBA{R: 40, G: 160, B: 240, A: 255})
		}
	}
	var pngBuf bytes.Buffer
	_ = png.Encode(&pngBuf, pngImg)
	chartBytes := pngBuf.Bytes()
	_ = os.WriteFile(filepath.Join(outDir, "chart.png"), chartBytes, 0o644)

	f, _ := os.OpenFile(transcriptPath, os.O_WRONLY|os.O_APPEND, 0o600)
	_, _ = f.WriteString(`{"timestamp":"2026-11-23T10:00:02Z","type":"response_item","payload":{"type":"message","id":"m2","role":"assistant","content":[{"type":"output_text","text":"Hi back! ![preview](out/chart.png)"}]}}` + "\n")
	_ = f.Close()
	msgEv := phone.waitFrame(t, func(f *sidekickv1.Frame) bool {
		return f.GetEvent().GetMessage() != nil && f.GetEvent().GetMessage().Seq == 2
	})
	evMsg := msgEv.GetEvent().GetMessage()
	if evMsg.Parts[0].GetText().Text != "Hi back! ![preview](out/chart.png)" {
		t.Fatalf("unexpected live message: %+v", msgEv)
	}
	var mediaID string
	for _, p := range evMsg.Parts {
		if mp := p.GetMedia(); mp != nil {
			mediaID = mp.MediaId
		}
	}
	if mediaID == "" {
		t.Fatalf("expected MediaPart attached to live message, got %+v", evMsg.Parts)
	}

	// Keys request works.
	phone.sendFrame(t, &sidekickv1.Frame{Id: 7, Body: &sidekickv1.Frame_Keys{
		Keys: &sidekickv1.KeysRequest{SessionId: sessionID, Keys: []sidekickv1.Key{sidekickv1.Key_KEY_CTRL_C}},
	}})
	_ = phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 7 && f.GetAck() != nil })

	// 5. Disconnect and reconnect with Noise KK (using pinned keys, no PSK), then fetch returned PNG.
	phone.close()
	time.Sleep(60 * time.Millisecond)
	phone.connectKK(t)
	phone.sendFrame(t, &sidekickv1.Frame{Id: 8, Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{Agent: "phone/kk", Capabilities: []string{"chat_identity_v2"}}}})
	kkHello := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 8 })
	if kkHello.GetHello() == nil {
		t.Fatalf("KK hello failed: %+v", kkHello)
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 9, Body: &sidekickv1.Frame_GetMedia{
		GetMedia: &sidekickv1.GetMediaRequest{MediaId: mediaID},
	}})
	mediaResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 9 })
	gotPNG := mediaResp.GetMedia_().GetData()
	wantSum := sha256.Sum256(chartBytes)
	gotSum := sha256.Sum256(gotPNG)
	if !bytes.Equal(gotSum[:], wantSum[:]) || !bytes.Equal(gotPNG, chartBytes) {
		t.Fatalf("GetMedia returned wrong bytes: got %d want %d", len(gotPNG), len(chartBytes))
	}

	// 6. Revoking phone device kicks its WS connection.
	_ = st.RevokeDevice(ctx, user.ID, pDev.ID)
	hub.RevokeDevice(pDev.ID)
	time.Sleep(100 * time.Millisecond)
	if hub.IsOnline(pDev.ID) {
		t.Fatal("expected revoked phone offline")
	}
	phone.close()

	// 7. Verify bridge pin mismatch defense: attacker using same phone ID with wrong static key fails KK.
	otherKey, _ := bridge.LoadOrCreateIdentity(filepath.Join(tmp, "attacker.key"))
	_, _ = st.CreateDevice(ctx, store.Device{
		ID: uuid.NewString(), UserID: user.ID, Kind: "phone", Name: "evil", Pubkey: otherKey.PubkeyBase64(),
	})
	pinned, ok := peers.Get(pDev.ID)
	if !ok || string(pinned) != string(phoneIDKey.Public[:]) {
		t.Fatalf("expected bridge to have pinned real phone public key")
	}
	if err := peers.Verify(pDev.ID, otherKey.Public[:]); err != noise.ErrPinMismatch {
		t.Fatalf("expected ErrPinMismatch for attacker key, got %v", err)
	}
}
