package bridge

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// ControlRequest is the single-line JSON request accepted over the bridge unix socket.
type ControlRequest struct {
	Anchor   string   `json:"anchor,omitempty"`
	Server   string   `json:"server,omitempty"`
	Cmd      string   `json:"cmd"`
	ID       string   `json:"id,omitempty"`
	Tool     string   `json:"tool,omitempty"`
	Cwd      string   `json:"cwd,omitempty"`
	Resume   string   `json:"resume,omitempty"`
	Instance string   `json:"instance,omitempty"`
	Text     string   `json:"text,omitempty"`
	Submit   bool     `json:"submit,omitempty"`
	Keys     []string `json:"keys,omitempty"`
	Lines    int      `json:"lines,omitempty"`
	Conv     string   `json:"conv,omitempty"`
	After    uint64   `json:"after,omitempty"`
	Limit    uint32   `json:"limit,omitempty"`
	PSK      string   `json:"psk,omitempty"`
}

// ControlResponse is the single-line JSON response returned over the bridge unix socket.
type ControlResponse struct {
	OK       bool                       `json:"ok"`
	Code     string                     `json:"code,omitempty"`
	Error    string                     `json:"error,omitempty"`
	Sessions []*sidekickv1.Session      `json:"sessions,omitempty"`
	Session  *sidekickv1.Session        `json:"session,omitempty"`
	ANSI     string                     `json:"ansi,omitempty"`
	Cols     uint32                     `json:"cols,omitempty"`
	Rows     uint32                     `json:"rows,omitempty"`
	Status   map[string]any             `json:"status,omitempty"`
	Messages []*sidekickv1.Message      `json:"messages,omitempty"`
	History  []*sidekickv1.HistoryEntry `json:"history,omitempty"`
	HasMore  bool                       `json:"has_more,omitempty"`
	Reset    bool                       `json:"reset,omitempty"`
}

// ExtraHandler allows plugging P2 history or P4 enroll PSK handoff into the socket server.
type ExtraHandler func(ctx context.Context, req ControlRequest) (ControlResponse, bool)

// SocketServer exposes Service over a 0600 unix domain socket.
type SocketServer struct {
	svc      *Service
	sockPath string
	extra    ExtraHandler
	ln       net.Listener
	mu       sync.Mutex
	closed   bool
	onStop   func()
}

// NewSocketServer creates a unix socket control server for svc.
func NewSocketServer(svc *Service, sockPath string, extra ExtraHandler, onStop func()) *SocketServer {
	return &SocketServer{
		svc:      svc,
		sockPath: sockPath,
		extra:    extra,
		onStop:   onStop,
	}
}

// ListenAndServe binds sockPath (mode 0600) and serves requests until ctx cancels or Close is called.
func (s *SocketServer) ListenAndServe(ctx context.Context) error {
	if err := os.MkdirAll(filepath.Dir(s.sockPath), 0o700); err != nil {
		return err
	}
	// Remove stale socket if not actively listening.
	if _, err := os.Stat(s.sockPath); err == nil {
		conn, derr := net.Dial("unix", s.sockPath)
		if derr == nil {
			_ = conn.Close()
			return fmt.Errorf("bridge socket already active at %s", s.sockPath)
		}
		_ = os.Remove(s.sockPath)
	}

	ln, err := net.Listen("unix", s.sockPath)
	if err != nil {
		return err
	}
	if err := os.Chmod(s.sockPath, 0o600); err != nil {
		_ = ln.Close()
		return err
	}
	s.mu.Lock()
	s.ln = ln
	s.mu.Unlock()

	defer func() {
		_ = s.Close()
	}()

	go func() {
		<-ctx.Done()
		_ = s.Close()
	}()

	for {
		conn, err := ln.Accept()
		if err != nil {
			s.mu.Lock()
			closed := s.closed
			s.mu.Unlock()
			if closed || errors.Is(err, net.ErrClosed) {
				return nil
			}
			return err
		}
		go s.handleConn(ctx, conn)
	}
}

// Close closes the unix socket listener and removes the socket file.
func (s *SocketServer) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return nil
	}
	s.closed = true
	var err error
	if s.ln != nil {
		err = s.ln.Close()
	}
	_ = os.Remove(s.sockPath)
	return err
}

func (s *SocketServer) handleConn(ctx context.Context, conn net.Conn) {
	defer func() {
		_ = conn.Close()
	}()
	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 4096), 4*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var req ControlRequest
		if err := json.Unmarshal([]byte(line), &req); err != nil {
			writeResp(conn, ControlResponse{OK: false, Code: "INVALID_ARGUMENT", Error: err.Error()})
			continue
		}
		if req.Cmd == "rpc_watch" {
			s.watchRPC(ctx, conn, req)
			return
		}
		resp := s.dispatch(ctx, req)
		writeResp(conn, resp)
	}
}

func writeResp(conn net.Conn, resp ControlResponse) {
	b, _ := json.Marshal(resp)
	_, _ = conn.Write(append(b, '\n'))
}

func errResp(err error) ControlResponse {
	var be *Error
	if errors.As(err, &be) {
		return ControlResponse{OK: false, Code: be.Code.String(), Error: be.Message}
	}
	return ControlResponse{OK: false, Code: sidekickv1.ErrorCode_ERROR_CODE_INTERNAL.String(), Error: err.Error()}
}

func (s *SocketServer) dispatch(ctx context.Context, req ControlRequest) ControlResponse {
	if s.extra != nil {
		if resp, handled := s.extra(ctx, req); handled {
			return resp
		}
	}
	switch req.Cmd {
	case "rpc_takeover":
		if req.Server == "" || req.ID == "" || req.Conv == "" {
			return ControlResponse{Error: "Missing editor or conversation"}
		}
		res, err := s.svc.openInNvimTarget(ctx, "local-ctl", &sidekickv1.OpenInNvimRequest{SessionId: req.ID, ConversationId: req.Conv, StopRemoteRpc: true}, req.Server)
		if err != nil {
			return errResp(err)
		}
		if !res.Opened {
			return ControlResponse{Error: res.Message}
		}
		return ControlResponse{OK: true}
	case "rpc_list":
		var live []*sidekickv1.Session
		for _, session := range s.svc.Runtime.List() {
			if session.GetLive() {
				live = append(live, session)
			}
		}
		return ControlResponse{OK: true, Sessions: live}
	case "rpc_result":
		rt := s.svc.Runtime.Get(req.ID)
		if rt == nil || req.After == 0 || rt.ProtoSession().GetConversation().GetId() != req.Conv {
			return ControlResponse{Error: "Session unavailable"}
		}
		m := rpcAnchor(rt, req)
		if m == nil {
			return ControlResponse{Error: "History changed"}
		}
		var outputs []string
		for _, part := range m.Parts {
			if result := part.GetToolResult(); result != nil {
				outputs = append(outputs, toolOutput(result, 128*1024))
			}
		}
		return ControlResponse{OK: true, Status: map[string]any{"output": strings.Join(outputs, "\n")}}
	case "rpc_send":
		release, gateErr := s.svc.reserveRPC(req.ID, false)
		if gateErr != nil {
			return errResp(gateErr)
		}
		defer release()
		if len(req.Text) > s.svc.Cfg.MaxInputBytes {
			return ControlResponse{Error: "Message exceeds input limit"}
		}
		rt := s.svc.Runtime.Get(req.ID)
		if rt == nil || !rt.ProtoSession().GetLive() || req.Conv != rt.ProtoSession().GetConversation().GetId() || strings.TrimSpace(req.Text) == "" || !s.svc.Cfg.ValidateTool(rt.Tool()) {
			return ControlResponse{Error: "Conversation changed or unavailable. Reopen before sending."}
		}
		err := rt.SendPrompt(ctx, req.Text)
		s.svc.auditAction("local-ctl", "input", req.ID, len(req.Text), req.Text, err == nil, "")
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true}
	case "sessions", "list":
		sessions, err := s.svc.ListSessions(ctx)
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true, Sessions: sessions}
	case "start":
		sess, err := s.svc.StartSession(ctx, "local-ctl", req.Tool, req.Cwd, req.Resume, req.Instance)
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true, Session: sess}
	case "capture":
		capture, err := s.svc.Capture(ctx, req.ID, req.Lines)
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true, ANSI: string(capture.ANSI), Cols: capture.Cols, Rows: capture.Rows}
	case "input":
		if err := s.svc.Input(ctx, "local-ctl", req.ID, req.Text, req.Submit); err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true}
	case "keys":
		keys, err := ParseKeys(req.Keys)
		if err != nil {
			return ControlResponse{OK: false, Code: sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT.String(), Error: err.Error()}
		}
		if err := s.svc.Keys(ctx, "local-ctl", req.ID, keys); err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true}
	case "stop":
		if req.ID == "" {
			if s.onStop != nil {
				go s.onStop()
			}
			return ControlResponse{OK: true}
		}
		if err := s.svc.StopSession(ctx, "local-ctl", req.ID); err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true}
	case "history":
		entries, _, err := s.svc.ListHistory(ctx, req.Tool, req.Cwd, req.Limit, "")
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true, History: entries}
	case "messages":
		msgs, more, err := s.svc.GetMessages(ctx, req.Tool, req.Conv, req.After, req.Limit)
		if err != nil {
			return errResp(err)
		}
		return ControlResponse{OK: true, Messages: msgs, HasMore: more}
	case "status":
		return ControlResponse{
			OK: true,
			Status: map[string]any{
				"pid":        os.Getpid(),
				"socket":     s.sockPath,
				"workspaces": s.svc.Workspaces(),
				"tools":      s.svc.Cfg.Tools,
			},
		}
	default:
		return ControlResponse{OK: false, Code: "INVALID_ARGUMENT", Error: "unknown cmd: " + req.Cmd}
	}
}

// ParseKeys converts CLI key names (e.g. "enter", "ctrl_c", "KEY_CTRL_C") into protocol Key enums.
func ParseKeys(names []string) ([]sidekickv1.Key, error) {
	keyAliases := map[string]sidekickv1.Key{
		"enter":     sidekickv1.Key_KEY_ENTER,
		"escape":    sidekickv1.Key_KEY_ESCAPE,
		"esc":       sidekickv1.Key_KEY_ESCAPE,
		"tab":       sidekickv1.Key_KEY_TAB,
		"shift_tab": sidekickv1.Key_KEY_SHIFT_TAB,
		"btab":      sidekickv1.Key_KEY_SHIFT_TAB,
		"backspace": sidekickv1.Key_KEY_BACKSPACE,
		"bspace":    sidekickv1.Key_KEY_BACKSPACE,
		"up":        sidekickv1.Key_KEY_UP,
		"down":      sidekickv1.Key_KEY_DOWN,
		"left":      sidekickv1.Key_KEY_LEFT,
		"right":     sidekickv1.Key_KEY_RIGHT,
		"ctrl_c":    sidekickv1.Key_KEY_CTRL_C,
		"c-c":       sidekickv1.Key_KEY_CTRL_C,
		"ctrl_d":    sidekickv1.Key_KEY_CTRL_D,
		"c-d":       sidekickv1.Key_KEY_CTRL_D,
	}
	out := make([]sidekickv1.Key, 0, len(names))
	for _, raw := range names {
		norm := strings.ToLower(strings.TrimPrefix(strings.TrimSpace(raw), "KEY_"))
		k, ok := keyAliases[norm]
		if !ok {
			return nil, fmt.Errorf("unknown key %q", raw)
		}
		out = append(out, k)
	}
	return out, nil
}

// CallSocket sends a single ControlRequest to sockPath and returns the decoded response.
func CallSocket(sockPath string, req ControlRequest) (ControlResponse, error) {
	conn, err := net.Dial("unix", sockPath)
	if err != nil {
		return ControlResponse{}, err
	}
	defer func() {
		_ = conn.Close()
	}()
	b, err := json.Marshal(req)
	if err != nil {
		return ControlResponse{}, err
	}
	if _, err := conn.Write(append(b, '\n')); err != nil {
		return ControlResponse{}, err
	}
	scanner := bufio.NewScanner(conn)
	scanner.Buffer(make([]byte, 4096), 16*1024*1024)
	if !scanner.Scan() {
		if err := scanner.Err(); err != nil {
			return ControlResponse{}, err
		}
		return ControlResponse{}, errors.New("eof from bridge socket")
	}
	var resp ControlResponse
	if err := json.Unmarshal(scanner.Bytes(), &resp); err != nil {
		return ControlResponse{}, err
	}
	return resp, nil
}
