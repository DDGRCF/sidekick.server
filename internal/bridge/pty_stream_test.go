package bridge

import (
	"bytes"
	"context"
	"fmt"
	"os/exec"
	"strings"
	"sync"
	"testing"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/mux"
)

func TestFrameOrderKeyForNativePty(t *testing.T) {
	if got := frameOrderKey(&sidekickv1.Frame{
		Body: &sidekickv1.Frame_PtyWrite{PtyWrite: &sidekickv1.PtyWriteRequest{SessionId: "s-pty"}},
	}); got != "sess\x00s-pty" {
		t.Fatalf("expected PtyWrite order key sess\\x00s-pty, got %q", got)
	}
	if got := frameOrderKey(&sidekickv1.Frame{
		Body: &sidekickv1.Frame_PtyResize{PtyResize: &sidekickv1.PtyResizeRequest{SessionId: "s-pty"}},
	}); got != "sess\x00s-pty" {
		t.Fatalf("expected PtyResize order key sess\\x00s-pty, got %q", got)
	}
	if got := frameOrderKey(&sidekickv1.Frame{
		Body: &sidekickv1.Frame_SwitchToTerminal{SwitchToTerminal: &sidekickv1.SwitchToTerminalRequest{SessionId: "s-rpc"}},
	}); got != "sess\x00s-rpc" {
		t.Fatalf("expected SwitchToTerminal order key sess\\x00s-rpc, got %q", got)
	}
}

func TestNativePtyShellStreamWriteAndResize(t *testing.T) {
	if _, err := exec.LookPath("tmux"); err != nil {
		t.Skip("tmux not installed")
	}
	ws := t.TempDir()
	sock := fmt.Sprintf("sidekick-pty-test-%d", time.Now().UnixNano())
	tm := mux.NewTmux(sock)
	t.Cleanup(func() {
		_, _, _ = func() ([]byte, []byte, error) {
			cmd := exec.Command("tmux", "-L", sock, "kill-server")
			out, err := cmd.CombinedOutput()
			return out, nil, err
		}()
	})

	cfg := config.DefaultBridgeConfig()
	cfg.Workspaces = []string{ws}
	svc := &Service{
		Cfg:      cfg,
		Tmux:     tm,
		StateDir: t.TempDir(),
		ops:      newOpRegistry(),
	}

	var (
		mu       sync.Mutex
		frames   []*sidekickv1.Frame
		ptyBytes bytes.Buffer
		lastMeta *sidekickv1.PtyOutput
	)
	notify := make(chan struct{}, 64)
	handler := NewRemoteHandler(svc, "sidekick-bridge/test", func(_ context.Context, _ string, f *sidekickv1.Frame) error {
		mu.Lock()
		frames = append(frames, f)
		if ev := f.GetEvent(); ev != nil && ev.GetPtyOutput() != nil {
			po := ev.GetPtyOutput()
			if len(po.GetData()) > 0 {
				ptyBytes.Write(po.GetData())
			}
			lastMeta = po
		}
		mu.Unlock()
		select {
		case notify <- struct{}{}:
		default:
		}
		return nil
	})
	defer handler.DropPeer("phone-1")

	ctx := context.Background()
	handler.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 1,
		Body: &sidekickv1.Frame_Hello{Hello: &sidekickv1.Hello{
			Agent:        "sidekick-android/test",
			Capabilities: []string{chatIdentityCap, "native_pty_v1"},
		}},
	})

	sess, err := svc.StartSessionWithOptions(ctx, "phone-1", &sidekickv1.StartSessionRequest{
		Tool: "shell",
		Cwd:  ws,
		Cols: 72,
		Rows: 22,
	}, "")
	if err != nil {
		t.Fatalf("start shell session: %v", err)
	}
	if sess.GetTool() != "shell" || sess.GetBackend() != sidekickv1.Backend_BACKEND_TMUX {
		t.Fatalf("unexpected shell session: %+v", sess)
	}

	handler.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 2,
		Body: &sidekickv1.Frame_Subscribe{Subscribe: &sidekickv1.SubscribeRequest{
			SessionId: sess.GetId(),
			Streams:   []sidekickv1.Stream{sidekickv1.Stream_STREAM_PTY},
		}},
	})

	// Wait for initial PTY attachment to produce output.
	deadline := time.Now().Add(4 * time.Second)
	for time.Now().Before(deadline) {
		mu.Lock()
		ready := lastMeta != nil && ptyBytes.Len() > 0
		mu.Unlock()
		if ready {
			break
		}
		select {
		case <-notify:
		case <-time.After(40 * time.Millisecond):
		}
	}
	mu.Lock()
	if lastMeta == nil || ptyBytes.Len() == 0 {
		mu.Unlock()
		t.Fatalf("expected initial PTY stream output")
	}
	if lastMeta.GetAttachedLocally() {
		mu.Unlock()
		t.Fatalf("remote phone PTY attach must not mark session as attached_locally")
	}
	mu.Unlock()

	// Write a UTF-8 command through PtyWrite and confirm clean output arrives.
	handler.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 3,
		Body: &sidekickv1.Frame_PtyWrite{PtyWrite: &sidekickv1.PtyWriteRequest{
			SessionId: sess.GetId(),
			Data:      []byte("printf 'OK_你好_SIDEKICK\\n'\r"),
		}},
	})

	deadline = time.Now().Add(4 * time.Second)
	found := false
	for time.Now().Before(deadline) {
		mu.Lock()
		found = strings.Contains(ptyBytes.String(), "OK_你好_SIDEKICK")
		mu.Unlock()
		if found {
			break
		}
		select {
		case <-notify:
		case <-time.After(40 * time.Millisecond):
		}
	}
	if !found {
		mu.Lock()
		got := ptyBytes.String()
		mu.Unlock()
		t.Fatalf("expected UTF-8 command output in PTY stream, got %q", got)
	}

	// Resize when detached locally should apply exact requested dimensions.
	handler.HandleFrame(ctx, "phone-1", &sidekickv1.Frame{
		Id: 4,
		Body: &sidekickv1.Frame_PtyResize{PtyResize: &sidekickv1.PtyResizeRequest{
			SessionId: sess.GetId(),
			Cols:      56,
			Rows:      28,
			Force:     false,
		}},
	})
	deadline = time.Now().Add(3 * time.Second)
	resized := false
	for time.Now().Before(deadline) {
		mu.Lock()
		resized = lastMeta != nil && lastMeta.GetCols() == 56 && lastMeta.GetRows() == 28
		mu.Unlock()
		if resized {
			break
		}
		select {
		case <-notify:
		case <-time.After(30 * time.Millisecond):
		}
	}
	if !resized {
		mu.Lock()
		m := lastMeta
		mu.Unlock()
		t.Fatalf("expected resized dimensions 56x28, got %+v", m)
	}
}
