package bridge

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

type watchTestSession struct {
	*fakePushSession
	done chan struct{}
}

func (w *watchTestSession) Subscribe(ctx context.Context, _ uint64) <-chan runtime.Event {
	events := make(chan runtime.Event, 1)
	events <- runtime.Event{Draft: &sidekickv1.StreamingDraft{Active: true, Text: "partial"}}
	go func() { <-ctx.Done(); close(w.done) }()
	return events
}

func TestLocalRPCWatchDisconnect(t *testing.T) {
	m := runtime.NewManager(t.TempDir(), nil)
	rt := &watchTestSession{&fakePushSession{id: "active", tool: "codex"}, make(chan struct{})}
	m.RegisterForTest(rt)
	s := NewSocketServer(&Service{Runtime: m}, "", nil, nil)
	client, server := net.Pipe()
	defer client.Close()
	_ = client.SetDeadline(time.Now().Add(time.Second * 3))
	go s.handleConn(context.Background(), server)
	if err := json.NewEncoder(client).Encode(ControlRequest{Cmd: "rpc_watch", ID: rt.id}); err != nil {
		t.Fatal(err)
	}
	dec := json.NewDecoder(client)
	var ack ControlResponse
	if err := dec.Decode(&ack); err != nil || ack.Session.GetId() != rt.id {
		t.Fatalf("%v %+v", err, ack)
	}
	var frame map[string]any
	if err := dec.Decode(&frame); err != nil || frame["text"] != "partial" {
		t.Fatalf("%v %+v", err, frame)
	}
	client.Close()
	select {
	case <-rt.done:
	case <-time.After(time.Second):
		t.Fatal("idle subscription leaked")
	}
	if m.Get(rt.id) != rt {
		t.Fatal("detaching must keep the RPC alive")
	}
	if s.dispatch(context.Background(), ControlRequest{Cmd: "rpc_send", ID: rt.id, Conv: "stale", Text: "test"}).OK {
		t.Fatal("accepted stale send")
	}
	if err := m.StopIfCurrent(rt.id, &fakePushSession{}); err == nil || m.Get(rt.id) != rt {
		t.Fatal("closed replacement")
	}
}

func TestNvimSharedViewRoundTrip(t *testing.T) {
	if _, err := exec.LookPath("nvim"); err != nil {
		t.Skip("no nvim")
	}
	root, _ := filepath.Abs("../../../..")
	if _, err := os.Stat(filepath.Join(root, "lua/sidekick/cli/rpc.lua")); err != nil {
		t.Skip("no editor checkout")
	}
	dir := t.TempDir()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	socket := filepath.Join(dir, "ctl")
	editor := filepath.Join(dir, "editor.sock")
	m := runtime.NewManager(dir, nil)
	rt := &watchTestSession{&fakePushSession{id: "active", tool: "codex"}, make(chan struct{})}
	m.RegisterForTest(rt)
	s := NewSocketServer(&Service{Runtime: m}, socket, nil, nil)
	go func() { _ = s.ListenAndServe(ctx) }()
	cmd := exec.CommandContext(ctx, "nvim", "--headless", "-u", "NONE", "-i", "NONE", "--listen", editor, "+lua vim.opt.rtp:prepend(vim.env.TEST_RTP)")
	cmd.Env = append(os.Environ(), "SIDEKICK_BRIDGE_SOCKET="+socket, "TEST_RTP="+root, "XDG_STATE_HOME="+dir, "XDG_CACHE_HOME="+dir)
	cmd.Stderr = os.Stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	defer func() { cancel(); _ = cmd.Wait() }()
	for i := 0; i < 150; i++ {
		if _, err := os.Stat(editor); err == nil {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if err := defaultOpenNvim(ctx, editor, nvimOpenPayload{Shared: true, Tool: "codex", SID: "active"}); err != nil {
		t.Fatal(err)
	}
	out, err := exec.CommandContext(ctx, "nvim", "--headless", "--server", editor, "--remote-expr", `luaeval('vim.wait(2000,function() for _,w in ipairs(vim.api.nvim_list_wins()) do if vim.tbl_contains(vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w),0,-1,false),"partial") then return true end end end,20)')`).CombinedOutput()
	if err != nil || strings.TrimSpace(string(out)) != "true" {
		t.Fatalf("shared draft missing: %s %v", out, err)
	}
}

func TestNvimTakeoverGuardsAndRollback(t *testing.T) {
	svc, hm, ws, key := setupOwnerAttachEnv(t, "conv-1")
	defer svc.Close()
	delete(hm.sessions, key)
	var spawns atomic.Int32
	countSpawnsFactory(svc, &spawns, piOwnerScript)
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	rt, err := svc.Runtime.Start(ctx, "pi", ws, "conv-1", "abcd0123")
	if err != nil {
		t.Fatal(err)
	}
	srv := filepath.Join(t.TempDir(), "test.sock")
	if err := os.WriteFile(srv, nil, 0600); err != nil {
		t.Fatal(err)
	}
	data, _ := json.Marshal(map[string]state.NvimServerRecord{srv: {Server: srv, Cwd: ws, PID: os.Getpid()}})
	if err := os.WriteFile(filepath.Join(svc.StateDir, "nvim-servers.json"), data, 0600); err != nil {
		t.Fatal(err)
	}
	req := &sidekickv1.OpenInNvimRequest{SessionId: rt.ID(), Tool: "pi", Cwd: ws, ConversationId: "conv-1"}
	checkOK := false
	svc.openNvimFn = func(_ context.Context, _ string, p nvimOpenPayload) error {
		if p.Shared || p.Check && checkOK {
			return nil
		}
		return errors.New("editor unavailable")
	}
	res, err := svc.OpenInNvim(ctx, "phone", req)
	if err != nil || !res.GetOpened() || svc.Runtime.Get(rt.ID()) != rt {
		t.Fatalf("share: %v %v", res, err)
	}
	req.StopRemoteRpc = true
	res, err = svc.OpenInNvim(ctx, "phone", req)
	if err != nil || res.GetOpened() || svc.Runtime.Get(rt.ID()) != rt {
		t.Fatalf("preflight: %v %v", res, err)
	}
	checkOK = true
	res, err = svc.openInNvimTarget(ctx, "local-ctl", req, srv)
	restored := svc.Runtime.Get(rt.ID())
	if err != nil || res.GetOpened() || restored == nil || restored == rt || restored.ProtoSession().GetConversation().GetId() != "conv-1" || spawns.Load() != 2 {
		t.Fatalf("rollback: %v %v spawns=%d", res, err, spawns.Load())
	}
}
