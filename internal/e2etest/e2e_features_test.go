package e2etest

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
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
	"github.com/google/uuid"
)

type multiSessionMux struct {
	mu       sync.Mutex
	sessions map[string]mux.Session
	screens  map[string]string
	inputs   map[string][]string
}

func (m *multiSessionMux) Name() string { return "tmux" }

func (m *multiSessionMux) List(_ context.Context) ([]mux.Session, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	out := make([]mux.Session, 0, len(m.sessions))
	for _, s := range m.sessions {
		out = append(out, s)
	}
	return out, nil
}

func (m *multiSessionMux) Start(_ context.Context, spec mux.StartSpec) (mux.Session, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	s := mux.Session{ID: spec.SID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX}
	m.sessions[spec.SID] = s
	return s, nil
}

func (m *multiSessionMux) Capture(_ context.Context, id string, _ int) (mux.ScreenCapture, error) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[id]; !ok {
		return mux.ScreenCapture{}, mux.ErrNotFound
	}
	return mux.ScreenCapture{ANSI: []byte(m.screens[id]), Cols: 80, Rows: 24}, nil
}

func (m *multiSessionMux) Input(_ context.Context, id, text string, _, _ bool) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	m.inputs[id] = append(m.inputs[id], text)
	return nil
}

func (m *multiSessionMux) Keys(_ context.Context, _ string, _ []sidekickv1.Key) error { return nil }

func (m *multiSessionMux) Stop(_ context.Context, id string) error {
	m.mu.Lock()
	defer m.mu.Unlock()
	if _, ok := m.sessions[id]; !ok {
		return mux.ErrNotFound
	}
	delete(m.sessions, id)
	return nil
}

func TestE2EFilesCommandsMediaUploadAndHandoverOverNoiseWSS(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	st, err := store.Open(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = st.Close() }()
	if err := st.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	priv, err := auth.LoadOrCreateEd25519Key(filepath.Join(t.TempDir(), "jwt.pem"))
	if err != nil {
		t.Fatal(err)
	}
	authSrv := auth.NewServer(config.DefaultRelayConfig(), st, priv)
	hub := relayhub.New(st)
	authSrv.WSHandler = hub.ServeGin
	authSrv.IsDeviceOnline = hub.IsOnline
	ts := httptest.NewServer(authSrv.Router())
	defer ts.Close()
	wsURL := "ws" + strings.TrimPrefix(ts.URL, "http")

	user, _ := st.UpsertGitHubUser(ctx, uuid.NewString(), 2, "bob", "Bob", "")
	tmp := t.TempDir()
	bridgeCfgDir := filepath.Join(tmp, "bridge-cfg")
	bridgeKey, _ := bridge.LoadOrCreateIdentity(filepath.Join(bridgeCfgDir, "identity.key"))
	phoneKey, _ := bridge.LoadOrCreateIdentity(filepath.Join(tmp, "phone.key"))

	bDev, _ := st.CreateDevice(ctx, store.Device{
		ID: uuid.NewString(), UserID: user.ID, Kind: "bridge", Name: "devbox", Pubkey: bridgeKey.PubkeyBase64(),
	})
	pDev, _ := st.CreateDevice(ctx, store.Device{
		ID: uuid.NewString(), UserID: user.ID, Kind: "phone", Name: "phone", Pubkey: phoneKey.PubkeyBase64(),
	})
	bTok, _, _ := auth.IssueAccessToken(priv, user.ID, bDev.ID, time.Hour)
	pTok, _, _ := auth.IssueAccessToken(priv, user.ID, pDev.ID, time.Hour)

	wsDir := filepath.Join(tmp, "repo")
	_ = os.MkdirAll(filepath.Join(wsDir, "src"), 0o755)
	_ = os.MkdirAll(filepath.Join(wsDir, ".claude", "commands"), 0o755)
	_ = os.WriteFile(filepath.Join(wsDir, "src", "SessionScreen.kt"), []byte("package app\n"), 0o644)
	_ = os.WriteFile(filepath.Join(wsDir, ".claude", "commands", "shipit.md"), []byte("Ship checklist command"), 0o644)

	stateDir := filepath.Join(tmp, "state")
	_ = os.MkdirAll(stateDir, 0o755)
	srcSID, _ := sid.SID("claude", wsDir, "aaaa1111")
	dstSID, _ := sid.SID("codex", wsDir, "bbbb2222")
	writeState := func(id, tool string) {
		raw, _ := json.Marshal(map[string]any{"tool": tool, "cwd": wsDir})
		_ = os.WriteFile(filepath.Join(stateDir, id+".json"), raw, 0o600)
	}
	writeState(srcSID, "claude")
	writeState(dstSID, "codex")

	bCfg := config.DefaultBridgeConfig()
	bCfg.Workspaces = []string{wsDir}
	bCfg.Tools = []string{"claude", "codex"}
	bCfg.StateDir = stateDir
	bCfg.AuditLog = filepath.Join(tmp, "audit.jsonl")
	svc, err := bridge.NewService(bCfg)
	if err != nil {
		t.Fatal(err)
	}
	mm := &multiSessionMux{
		sessions: map[string]mux.Session{
			srcSID: {ID: srcSID, Tool: "claude", Backend: sidekickv1.Backend_BACKEND_TMUX},
			dstSID: {ID: dstSID, Tool: "codex", Backend: sidekickv1.Backend_BACKEND_TMUX},
		},
		screens: map[string]string{
			srcSID: "\x1b[32mclaude implemented UploadMedia\x1b[0m",
		},
		inputs: make(map[string][]string),
	}
	svc.Tmux = mm
	svc.Zellij = nil
	svc.History = history.NewRegistry(nil)

	peers, _ := noise.LoadPeerStore(filepath.Join(tmp, "peers.json"))
	dhKey, _ := noise.DHKeyFromPrivate(bridgeKey.Private)
	rc := relayclient.New(
		wsURL, bDev.ID, bridgeCfgDir, dhKey, peers, audit.New(bCfg.AuditLog), nil,
		bridge.Credentials{AccessToken: bTok}, nil,
	)
	rc.InitialBackoff = 20 * time.Millisecond
	rc.MaxBackoff = 100 * time.Millisecond
	rh := bridge.NewRemoteHandler(svc, "sidekick-bridge/e2e-full", rc.SendFrame)
	rc.OnFrame = rh.HandleFrame
	rc.OnPeerOffline = rh.DropPeer
	psk, _ := noise.GeneratePSK()
	rc.SetEnrollPSK(psk, time.Minute)
	go func() { _ = rc.Run(ctx) }()

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) && !hub.IsOnline(bDev.ID) {
		time.Sleep(20 * time.Millisecond)
	}
	if !hub.IsOnline(bDev.ID) {
		t.Fatal("bridge offline")
	}

	phone := &fakePhone{
		id:        pDev.ID,
		token:     pTok,
		wsBaseURL: wsURL,
		staticKey: phoneKey,
		bridgeID:  bDev.ID,
	}
	phone.connectXXpsk3(t, psk)
	defer phone.close()

	// 1. ListFiles over Noise WSS
	phone.sendFrame(t, &sidekickv1.Frame{Id: 10, Body: &sidekickv1.Frame_ListFiles{
		ListFiles: &sidekickv1.ListFilesRequest{SessionId: srcSID, Query: "SessionScreen", Limit: 10},
	}})
	filesResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 10 })
	if len(filesResp.GetFiles().GetFiles()) != 1 || filesResp.GetFiles().GetFiles()[0].RelPath != "src/SessionScreen.kt" {
		t.Fatalf("unexpected ListFiles response: %+v", filesResp)
	}

	// 2. ListCommands over Noise WSS
	phone.sendFrame(t, &sidekickv1.Frame{Id: 11, Body: &sidekickv1.Frame_ListCommands{
		ListCommands: &sidekickv1.ListCommandsRequest{SessionId: srcSID, Tool: "claude"},
	}})
	cmdResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 11 })
	foundShipit := false
	for _, c := range cmdResp.GetCommands().GetCommands() {
		if c.Name == "shipit" {
			foundShipit = true
			break
		}
	}
	if !foundShipit {
		t.Fatalf("expected project command shipit in ListCommands response, got %+v", cmdResp.GetCommands())
	}

	// 3. Chunked UploadMedia (phone -> relay -> bridge disk) + GetMedia read-back
	videoBytes := bytes.Repeat([]byte("MP4-E2E-UPLOAD-"), 22*1024) // 330 KiB across 2 chunks
	videoSha := sha256.Sum256(videoBytes)
	split := bridge.DefaultMediaChunkBytes
	phone.sendFrame(t, &sidekickv1.Frame{Id: 12, Body: &sidekickv1.Frame_UploadMedia{
		UploadMedia: &sidekickv1.UploadMediaRequest{
			UploadId:  "e2e-up-1",
			SessionId: srcSID,
			Kind:      sidekickv1.MediaKind_MEDIA_KIND_VIDEO,
			MimeType:  "video/mp4",
			Filename:  "repro.mp4",
			TotalSize: uint64(len(videoBytes)),
			Offset:    0,
			Data:      videoBytes[:split],
			Eof:       false,
		},
	}})
	up1 := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 12 })
	if up1.GetUploadMediaResp().GetCommitted() {
		t.Fatalf("expected uncommitted on chunk 1")
	}

	phone.sendFrame(t, &sidekickv1.Frame{Id: 13, Body: &sidekickv1.Frame_UploadMedia{
		UploadMedia: &sidekickv1.UploadMediaRequest{
			UploadId:    "e2e-up-1",
			SessionId:   srcSID,
			Kind:        sidekickv1.MediaKind_MEDIA_KIND_VIDEO,
			MimeType:    "video/mp4",
			Filename:    "repro.mp4",
			TotalSize:   uint64(len(videoBytes)),
			Offset:      uint64(split),
			Data:        videoBytes[split:],
			Eof:         true,
			Sha256Plain: videoSha[:],
		},
	}})
	up2 := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 13 })
	relPath := up2.GetUploadMediaResp().GetRelPath()
	if !up2.GetUploadMediaResp().GetCommitted() || !strings.HasPrefix(relPath, ".sidekick/attachments/") {
		t.Fatalf("unexpected upload commit response: %+v", up2)
	}
	diskBytes, err := os.ReadFile(filepath.Join(wsDir, filepath.FromSlash(relPath)))
	if err != nil || !bytes.Equal(diskBytes, videoBytes) {
		t.Fatalf("uploaded disk file mismatch: err=%v len=%d", err, len(diskBytes))
	}

	// 4. HandoverSession over Noise WSS (claude -> existing codex session)
	phone.sendFrame(t, &sidekickv1.Frame{Id: 14, Body: &sidekickv1.Frame_HandoverSession{
		HandoverSession: &sidekickv1.HandoverSessionRequest{
			SourceSessionId: srcSID,
			TargetTool:      "codex",
			TargetSessionId: dstSID,
			HandoverNote:    "接手完成视频端到端验证",
			IncludeContext:  true,
		},
	}})
	hoResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 14 })
	if hoResp.GetHandoverSessionResp().GetTargetSession().GetId() != dstSID {
		t.Fatalf("unexpected handover target: %+v", hoResp)
	}
	mm.mu.Lock()
	delivered := mm.inputs[dstSID]
	mm.mu.Unlock()
	if len(delivered) != 1 || !strings.Contains(delivered[0], "接手完成视频端到端验证") || !strings.Contains(delivered[0], "claude implemented UploadMedia") {
		t.Fatalf("unexpected handover payload delivered to target session: %#v", delivered)
	}

	// 5. StopSession over Noise WSS
	phone.sendFrame(t, &sidekickv1.Frame{Id: 15, Body: &sidekickv1.Frame_StopSession{
		StopSession: &sidekickv1.StopSessionRequest{SessionId: dstSID},
	}})
	stopResp := phone.waitFrame(t, func(f *sidekickv1.Frame) bool { return f.ReplyTo == 15 })
	if stopResp.GetAck() == nil {
		t.Fatalf("expected ack on StopSession, got %+v", stopResp)
	}
}
