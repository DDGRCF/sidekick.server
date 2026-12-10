package bridge

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/writerlock"
	"github.com/creack/pty"
)

const (
	minPtyCols       = 20
	maxPtyCols       = 400
	minPtyRows       = 8
	maxPtyRows       = 200
	maxPtyWriteBytes = 64 * 1024
	ptyCoalesceDelay = 12 * time.Millisecond
	ptyFlushBytes    = 16 * 1024
)

func clampPtyDimensions(cols, rows uint32) (uint32, uint32) {
	if cols == 0 {
		cols = 80
	}
	if rows == 0 {
		rows = 24
	}
	if cols < minPtyCols {
		cols = minPtyCols
	} else if cols > maxPtyCols {
		cols = maxPtyCols
	}
	if rows < minPtyRows {
		rows = minPtyRows
	} else if rows > maxPtyRows {
		rows = maxPtyRows
	}
	return cols, rows
}

func ptyAttachEnv() []string {
	base := os.Environ()
	out := make([]string, 0, len(base)+4)
	hasUTF8Lang := false
	for _, kv := range base {
		switch {
		case strings.HasPrefix(kv, "TERM="),
			strings.HasPrefix(kv, "COLORTERM="),
			strings.HasPrefix(kv, "TMUX="),
			strings.HasPrefix(kv, "TMUX_PANE="):
			continue
		case strings.HasPrefix(kv, "LANG="):
			if strings.Contains(strings.ToUpper(kv), "UTF-8") || strings.Contains(strings.ToUpper(kv), "UTF8") {
				hasUTF8Lang = true
			}
			out = append(out, kv)
		default:
			out = append(out, kv)
		}
	}
	out = append(out, "TERM=xterm-256color", "COLORTERM=truecolor")
	if !hasUTF8Lang {
		out = append(out, "LANG=C.UTF-8")
	}
	return out
}

type ptyAttachment struct {
	sid  string
	tm   *mux.Tmux
	svc  *Service
	cmd  *exec.Cmd
	ptmx *os.File

	mu              sync.Mutex
	cols            uint32
	rows            uint32
	attachedLocally bool
	resizedOnce     atomic.Bool
	closed          atomic.Bool
}

func (a *ptyAttachment) Write(data []byte) error {
	if a == nil || a.closed.Load() {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "terminal stream is not active", nil)
	}
	if len(data) == 0 {
		return nil
	}
	if len(data) > maxPtyWriteBytes {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "pty write exceeds limit", nil)
	}
	a.mu.Lock()
	f := a.ptmx
	a.mu.Unlock()
	if f == nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "terminal stream is closed", nil)
	}
	_, err := f.Write(data)
	return err
}

func (a *ptyAttachment) snapshotMeta() (cols, rows uint32, attachedLocally bool) {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.cols, a.rows, a.attachedLocally
}

func (a *ptyAttachment) Resize(ctx context.Context, reqCols, reqRows uint32, force bool) (cols, rows uint32, desktopAttached bool, err error) {
	if a == nil || a.closed.Load() {
		return 0, 0, false, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "terminal stream is not active", nil)
	}
	reqCols, reqRows = clampPtyDimensions(reqCols, reqRows)

	paneCols, paneRows, totalClients, infoErr := a.tm.PaneInfo(ctx, a.sid)
	if infoErr != nil {
		return 0, 0, false, mapMuxErr(infoErr)
	}
	remoteCount := a.svc.remotePtyAttachCount(a.sid)
	desktopAttached = totalClients > remoteCount

	targetCols, targetRows := reqCols, reqRows
	if desktopAttached && !force {
		// Preserve desktop Neovim/terminal layout: keep PTY matched to the live desktop pane size.
		targetCols, targetRows = clampPtyDimensions(paneCols, paneRows)
	}

	a.mu.Lock()
	f := a.ptmx
	prevCols, prevRows := a.cols, a.rows
	a.cols = targetCols
	a.rows = targetRows
	a.attachedLocally = desktopAttached
	a.mu.Unlock()

	if f == nil {
		return 0, 0, false, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "terminal stream is closed", nil)
	}

	firstResize := !a.resizedOnce.Swap(true)
	dimsChanged := prevCols != targetCols || prevRows != targetRows

	if dimsChanged {
		if setErr := pty.Setsize(f, &pty.Winsize{
			Cols: uint16(targetCols),
			Rows: uint16(targetRows),
		}); setErr != nil {
			return targetCols, targetRows, desktopAttached, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "failed to resize pty", setErr)
		}
		if force && desktopAttached {
			_ = a.tm.ResizeWindow(ctx, a.sid, targetCols, targetRows)
		}
	}
	// Trigger a clean tmux client redraw without emitting Reset_=true so typing/IME resizes
	// never wipe the phone's live screen buffer with an empty reset frame.
	if firstResize || dimsChanged {
		_ = a.tm.RefreshClient(ctx, a.sid)
	}
	return targetCols, targetRows, desktopAttached, nil
}

func (a *ptyAttachment) Close() {
	if a == nil || !a.closed.CompareAndSwap(false, true) {
		return
	}
	a.mu.Lock()
	cmd := a.cmd
	f := a.ptmx
	a.ptmx = nil
	a.mu.Unlock()

	// Closing the PTY master and sending SIGHUP detaches the tmux attach client cleanly
	// without killing the underlying tmux session.
	if cmd != nil && cmd.Process != nil {
		_ = cmd.Process.Signal(syscall.SIGHUP)
	}
	if f != nil {
		_ = f.Close()
	}
	if cmd != nil {
		done := make(chan struct{})
		go func() {
			_ = cmd.Wait()
			close(done)
		}()
		select {
		case <-done:
		case <-time.After(800 * time.Millisecond):
			if cmd.Process != nil {
				_ = cmd.Process.Kill()
			}
			<-done
		}
	}
}

func (h *RemoteHandler) getPtyAttachment(peerID, sidStr string) *ptyAttachment {
	h.mu.Lock()
	defer h.mu.Unlock()
	if e := h.subs[subKey{peerID: peerID, sessionID: sidStr}]; e != nil {
		return e.pty
	}
	return nil
}

func (h *RemoteHandler) setPtyAttachment(peerID, sidStr string, gen uint64, att *ptyAttachment) bool {
	h.mu.Lock()
	defer h.mu.Unlock()
	e := h.subs[subKey{peerID: peerID, sessionID: sidStr}]
	if e == nil || e.gen != gen {
		return false
	}
	e.pty = att
	return true
}

func (h *RemoteHandler) streamPty(ctx context.Context, peerID, sidStr string, gen uint64) {
	tm, ok := h.Svc.Tmux.(*mux.Tmux)
	if !ok || tm == nil {
		h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
			SessionId: sidStr,
			Kind:      &sidekickv1.SessionEvent_Closed{Closed: &sidekickv1.SessionClosed{Reason: "tmux backend unavailable for native terminal"}},
		})
		return
	}

	paneCols, paneRows, totalClients, err := tm.PaneInfo(ctx, sidStr)
	if err != nil {
		if errors.Is(err, mux.ErrNotFound) {
			h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
				SessionId: sidStr,
				Kind:      &sidekickv1.SessionEvent_Closed{Closed: &sidekickv1.SessionClosed{Reason: "session closed"}},
			})
		}
		return
	}

	existingRemote := h.Svc.remotePtyAttachCount(sidStr)
	desktopAttached := totalClients > existingRemote
	initCols, initRows := clampPtyDimensions(paneCols, paneRows)

	tm.EnableMouse(ctx, sidStr)

	cmd := exec.Command(tm.BinaryPath(), tm.AttachArgs(sidStr)...)
	cmd.Env = ptyAttachEnv()

	ptmx, err := pty.StartWithSize(cmd, &pty.Winsize{
		Cols: uint16(initCols),
		Rows: uint16(initRows),
	})
	if err != nil {
		chatTraceWarn("pty.attach.failed", "sid", shortID(sidStr), "err", err.Error())
		return
	}

	h.Svc.incRemotePtyAttach(sidStr, 1)
	att := &ptyAttachment{
		sid:             sidStr,
		tm:              tm,
		svc:             h.Svc,
		cmd:             cmd,
		ptmx:            ptmx,
		cols:            initCols,
		rows:            initRows,
		attachedLocally: desktopAttached,
	}
	defer func() {
		att.Close()
		h.Svc.incRemotePtyAttach(sidStr, -1)
	}()

	if !h.setPtyAttachment(peerID, sidStr, gen, att) {
		return
	}

	// Cancel watcher closes the PTY master promptly when the subscription stops.
	go func() {
		<-ctx.Done()
		att.Close()
	}()

	// Monitor desktop attach/detach & external resize every 2s so phone stays in sync.
	go func() {
		ticker := time.NewTicker(2 * time.Second)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				pCols, pRows, clients, pErr := tm.PaneInfo(ctx, sidStr)
				if pErr != nil {
					continue
				}
				rem := h.Svc.remotePtyAttachCount(sidStr)
				nowDesktop := clients > rem
				pCols, pRows = clampPtyDimensions(pCols, pRows)
				curCols, curRows, curDesktop := att.snapshotMeta()
				if nowDesktop != curDesktop || pCols != curCols || pRows != curRows {
					att.mu.Lock()
					att.cols = pCols
					att.rows = pRows
					att.attachedLocally = nowDesktop
					att.mu.Unlock()
					h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
						SessionId: sidStr,
						Kind: &sidekickv1.SessionEvent_PtyOutput{PtyOutput: &sidekickv1.PtyOutput{
							Cols:            pCols,
							Rows:            pRows,
							AttachedLocally: nowDesktop,
						}},
					})
				}
			}
		}
	}()

	chunks := make(chan []byte, 32)
	go func() {
		defer close(chunks)
		buf := make([]byte, 8192)
		for {
			n, rerr := ptmx.Read(buf)
			if n > 0 {
				cp := make([]byte, n)
				copy(cp, buf[:n])
				select {
				case chunks <- cp:
				case <-ctx.Done():
					return
				}
			}
			if rerr != nil {
				if !errors.Is(rerr, io.EOF) && !att.closed.Load() {
					chatTraceDebug("pty.read.eof", "sid", shortID(sidStr), "err", rerr.Error())
				}
				return
			}
		}
	}()

	var pending []byte
	firstEmit := true
	timer := time.NewTimer(ptyCoalesceDelay)
	if !timer.Stop() {
		select {
		case <-timer.C:
		default:
		}
	}
	defer timer.Stop()
	timerRunning := false

	flush := func() {
		if len(pending) == 0 {
			return
		}
		payload := pending
		pending = nil
		cols, rows, desktop := att.snapshotMeta()
		h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
			SessionId: sidStr,
			Kind: &sidekickv1.SessionEvent_PtyOutput{PtyOutput: &sidekickv1.PtyOutput{
				Data:            payload,
				Cols:            cols,
				Rows:            rows,
				AttachedLocally: desktop,
				Reset_:          firstEmit,
			}},
		})
		firstEmit = false
	}

	for {
		select {
		case <-ctx.Done():
			return
		case data, ok := <-chunks:
			if !ok {
				flush()
				if ctx.Err() == nil {
					// Check whether the tmux session itself exited.
					if _, _, _, checkErr := tm.PaneInfo(context.Background(), sidStr); errors.Is(checkErr, mux.ErrNotFound) {
						h.sendEvent(ctx, peerID, &sidekickv1.SessionEvent{
							SessionId: sidStr,
							Kind:      &sidekickv1.SessionEvent_Closed{Closed: &sidekickv1.SessionClosed{Reason: "session closed"}},
						})
					}
				}
				return
			}
			pending = append(pending, data...)
			if len(pending) >= ptyFlushBytes {
				if timerRunning {
					if !timer.Stop() {
						select {
						case <-timer.C:
						default:
						}
					}
					timerRunning = false
				}
				flush()
			} else if !timerRunning {
				timer.Reset(ptyCoalesceDelay)
				timerRunning = true
			}
		case <-timer.C:
			timerRunning = false
			flush()
		}
	}
}

func (s *Service) incRemotePtyAttach(sessionID string, delta int) {
	s.ptyAttachMu.Lock()
	if s.ptyAttachCounts == nil {
		s.ptyAttachCounts = make(map[string]int)
	}
	next := s.ptyAttachCounts[sessionID] + delta
	if next <= 0 {
		delete(s.ptyAttachCounts, sessionID)
	} else {
		s.ptyAttachCounts[sessionID] = next
	}
	s.ptyAttachMu.Unlock()
}

func (s *Service) remotePtyAttachCount(sessionID string) int {
	s.ptyAttachMu.Lock()
	defer s.ptyAttachMu.Unlock()
	return s.ptyAttachCounts[sessionID]
}

func randomInstanceHex() string {
	var b [4]byte
	_, _ = rand.Read(b[:])
	return hex.EncodeToString(b[:])
}

func resolveDefaultShell() string {
	if sh := strings.TrimSpace(os.Getenv("SHELL")); sh != "" {
		if _, err := os.Stat(sh); err == nil {
			return sh
		}
	}
	for _, candidate := range []string{"/bin/zsh", "/bin/bash", "/bin/sh"} {
		if _, err := os.Stat(candidate); err == nil {
			return candidate
		}
	}
	return "/bin/sh"
}

func (s *Service) startShellSession(ctx context.Context, deviceID, resolvedCwd string, cols, rows uint32) (*sidekickv1.Session, error) {
	if s.Tmux == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "tmux backend unavailable", mux.ErrUnsupported)
	}
	instanceID := randomInstanceHex()
	sessionID, err := sid.SID("shell", resolvedCwd, instanceID)
	if err != nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "failed to derive shell session id", err)
	}
	shellBin := resolveDefaultShell()
	cols, rows = clampPtyDimensions(cols, rows)
	ms, err := s.Tmux.Start(ctx, mux.StartSpec{
		SID:  sessionID,
		Cwd:  resolvedCwd,
		Cmd:  []string{shellBin, "-l"},
		Cols: cols,
		Rows: rows,
	})
	if err != nil {
		s.auditAction(deviceID, "start", sessionID, 0, "shell", false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "failed to start shell terminal", err)
	}
	s.auditAction(deviceID, "start", sessionID, 0, "shell:"+resolvedCwd, true, "")
	return &sidekickv1.Session{
		Id:                 sessionID,
		Tool:               "shell",
		Cwd:                resolvedCwd,
		Title:              fmt.Sprintf("终端 · %s", shortDirLabel(resolvedCwd)),
		InstanceId:         instanceID,
		Backend:            ms.Backend,
		Live:               true,
		AttachedLocally:    false,
		LastActivityUnixMs: ms.LastActivityUnixMs,
		Activity:           sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE,
	}, nil
}

func shortDirLabel(cwd string) string {
	trimmed := strings.TrimRight(strings.TrimSpace(cwd), "/")
	if trimmed == "" {
		return "~"
	}
	idx := strings.LastIndexByte(trimmed, '/')
	if idx < 0 || idx+1 >= len(trimmed) {
		return trimmed
	}
	return trimmed[idx+1:]
}

func (s *Service) waitWriterLockReleased(ctx context.Context, tool, convID string) {
	// Give the exiting process a brief grace window to close SQLite/presence locks cleanly.
	select {
	case <-ctx.Done():
		return
	case <-time.After(250 * time.Millisecond):
	}
	cid := strings.TrimSpace(convID)
	if cid == "" || s.StateDir == "" {
		return
	}
	deadline := time.Now().Add(1500 * time.Millisecond)
	for time.Now().Before(deadline) {
		if writerlock.Status(s.StateDir, tool, cid) != "active" {
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(60 * time.Millisecond):
		}
	}
}

// SwitchToTerminal hot-switches a live headless RPC session to a native tmux TUI session
// resuming the same conversation id so the phone can attach a true VT100 PTY stream.
func (s *Service) SwitchToTerminal(ctx context.Context, deviceID string, req *sidekickv1.SwitchToTerminalRequest) (*sidekickv1.SwitchToTerminalResponse, error) {
	if req == nil || strings.TrimSpace(req.GetSessionId()) == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id is required", nil)
	}
	targetSID := strings.TrimSpace(req.GetSessionId())
	cols, rows := clampPtyDimensions(req.GetCols(), req.GetRows())

	res, err := s.ops.do(ctx, "switch-terminal\x00"+targetSID, 0, func(ctx context.Context) (any, error) {
		// Already a mux/PTY session: return it directly without restarting.
		if s.Runtime == nil || s.Runtime.Get(targetSID) == nil {
			if _, ms, err := s.findSessionBackend(ctx, targetSID); err == nil && ms != nil {
				for _, live := range s.listSessionsRaw(ctx) {
					if live.GetId() == ms.ID {
						return &sidekickv1.SwitchToTerminalResponse{Session: live}, nil
					}
				}
				return &sidekickv1.SwitchToTerminalResponse{
					Session: &sidekickv1.Session{
						Id:                 ms.ID,
						Tool:               ms.Tool,
						Cwd:                ms.Cwd,
						InstanceId:         ms.InstanceID,
						Backend:            ms.Backend,
						Live:               true,
						AttachedLocally:    ms.AttachedCount > s.remotePtyAttachCount(ms.ID),
						LastActivityUnixMs: ms.LastActivityUnixMs,
					},
				}, nil
			}
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "session not found", nil)
		}

		if s.Tmux == nil {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "tmux backend unavailable", mux.ErrUnsupported)
		}
		if s.Launcher == nil {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "launch helper unavailable", nil)
		}

		rtSess := s.Runtime.Get(targetSID)
		if rtSess == nil {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "session not found", nil)
		}
		tool := rtSess.Tool()
		cwd := rtSess.Cwd()
		snap := rtSess.ProtoSession()
		convID := ""
		if snap != nil && snap.GetConversation() != nil {
			convID = strings.TrimSpace(snap.GetConversation().GetId())
		}
		if !s.Cfg.ValidateTool(tool) {
			s.auditAction(deviceID, "switch_terminal", targetSID, 0, tool, false, "tool not allowed")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
		}
		resolvedCwd, err := s.validateWorkspace(cwd)
		if err != nil {
			s.auditAction(deviceID, "switch_terminal", targetSID, 0, cwd, false, err.Error())
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, err.Error(), err)
		}

		// Stop the headless RPC runtime first and invalidate its opRegistry cache so subsequent
		// switches cannot resurrect the dead RPC session id, then wait for single-writer locks
		// to clear before spawning the fresh tmux session with a distinct instance id.
		//
		// This is a process hand-over, not a view switch: the RPC agent is killed and a plain
		// TUI is started in its place. Killing it mid-turn aborts whatever it was doing, so a
		// running turn refuses the switch instead of silently discarding it.
		if cfg := rtSess.Config(); cfg != nil && cfg.GetIsRunning() {
			chatTrace("switch.terminal-refused", "sid", targetSID, "tool", tool, "conv", shortID(convID), "reason", "turn-running")
			s.auditAction(deviceID, "switch_terminal", targetSID, 0, tool, false, "turn_running")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE,
				"会话正在运行，等本轮结束后再切换终端（切换会重启 agent 进程）", nil)
		}
		chatTrace("switch.terminal", "sid", targetSID, "tool", tool, "conv", shortID(convID))
		_ = s.Runtime.Stop(ctx, targetSID)
		s.ops.invalidateSession(targetSID)
		s.waitWriterLockReleased(ctx, tool, convID)

		sess, err := s.startMuxSession(ctx, deviceID, tool, resolvedCwd, convID, randomInstanceHex(), cols, rows)
		if err != nil {
			s.auditAction(deviceID, "switch_terminal", targetSID, 0, tool, false, err.Error())
			return nil, err
		}
		s.invalidateSessionsCache()
		if s.History != nil {
			s.History.InvalidateListCache()
		}
		s.auditAction(deviceID, "switch_terminal", sess.GetId(), 0, tool+":"+resolvedCwd, true, "")
		return &sidekickv1.SwitchToTerminalResponse{Session: sess}, nil
	})
	if err != nil {
		return nil, err
	}
	return res.(*sidekickv1.SwitchToTerminalResponse), nil
}
