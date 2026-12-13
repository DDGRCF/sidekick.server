// Package bridge coordinates mux backends, launch helper, state reading,
// history parsing, and audit logging for both local ctl and remote E2E clients.
package bridge

import (
	"context"
	"errors"
	"fmt"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/audit"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/history"
	"github.com/DDGRCF/sidekick.server/internal/launch"
	"github.com/DDGRCF/sidekick.server/internal/mux"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
	"github.com/DDGRCF/sidekick.server/internal/writerlock"
)

// Error wraps an error with a protocol ErrorCode.
type Error struct {
	Code    sidekickv1.ErrorCode
	Message string
	Err     error
}

func (e *Error) Error() string {
	if e.Err != nil {
		return fmt.Sprintf("%s: %s: %v", e.Code.String(), e.Message, e.Err)
	}
	return fmt.Sprintf("%s: %s", e.Code.String(), e.Message)
}

func (e *Error) Unwrap() error { return e.Err }

func newErr(code sidekickv1.ErrorCode, msg string, err error) error {
	return &Error{Code: code, Message: msg, Err: err}
}

type sessionsFetchCall struct {
	done chan struct{}
	res  []*sidekickv1.Session
}

// Service implements all local and remote bridge operations.
type Service struct {
	rpcMu           sync.Mutex
	rpcWriters      map[string]int // positive = active calls, -1 = exclusive handoff
	Cfg             config.BridgeConfig
	ConfigPath      string
	Tmux            mux.Backend
	Zellij          mux.Backend
	Launcher        *launch.Launcher
	Audit           *audit.Logger
	History         *history.Registry
	Runtime         *runtime.Manager
	Media           *MediaStore
	files           *fileIndexCache
	StateDir        string
	ops             *opRegistry
	cfgMu           sync.RWMutex
	wsWriteMu       sync.Mutex
	convCacheMu     sync.RWMutex
	resolvedConv    map[string]string
	sessCacheMu     sync.Mutex
	sessCache       []*sidekickv1.Session
	sessCacheAt     time.Time
	sessFlight      *sessionsFetchCall
	wsCtxMu         sync.Mutex
	wsCtxCache      map[string]cachedWorkspaceCtx
	probeNvimFn     func(ctx context.Context, srv, cwd string) (*nvimSnapshotPayload, error)
	openNvimFn      func(ctx context.Context, srv string, payload nvimOpenPayload) error
	homeDirFn       func() (string, error)
	ptyAttachMu     sync.Mutex
	ptyAttachCounts map[string]int
	agentDefaults   *agentDefaultStore
}

// NewService constructs a bridge Service from cfg.
func NewService(cfg config.BridgeConfig) (*Service, error) {
	stateDir := cfg.StateDir
	if stateDir == "" {
		var err error
		stateDir, err = state.DefaultDir()
		if err != nil {
			return nil, err
		}
	}
	hist := history.NewRegistry(nil)
	defaults, err := newAgentDefaultStore(stateDir)
	if err != nil {
		return nil, err
	}
	rtMgr := runtime.NewManager(stateDir, hist)
	rtMgr.WithDefaultRuntimeModes(cfg.DefaultRuntimeMode, cfg.ToolRuntimeModes)
	rtMgr.WithDefaultThinkingLevels(cfg.DefaultThinkingLevel, cfg.ToolThinkingLevels)
	rtMgr.WithAgentDefaultProvider(func(tool string) runtime.AgentDefault {
		d := defaults.get(runtime.CanonicalTool(tool))
		if d == nil {
			return runtime.AgentDefault{}
		}
		return runtime.AgentDefault{Model: d.GetModel(), ThinkingLevel: d.GetThinkingLevel()}
	})
	return &Service{
		Cfg:           cfg,
		Tmux:          mux.NewTmux(cfg.TmuxSocket),
		Zellij:        mux.NewZellij(),
		Launcher:      launch.New(cfg.NvimRepo, stateDir),
		Audit:         audit.New(cfg.AuditLog),
		History:       hist,
		Runtime:       rtMgr,
		Media:         NewMediaStore(cfg.Workspaces),
		files:         newFileIndexCache(),
		StateDir:      stateDir,
		ops:           newOpRegistry(),
		resolvedConv:  make(map[string]string),
		agentDefaults: defaults,
	}, nil
}

// Workspaces returns a thread-safe snapshot of the configured workspace allowlist.
func (s *Service) Workspaces() []string {
	if s == nil {
		return nil
	}
	s.cfgMu.RLock()
	cp := append([]string(nil), s.Cfg.Workspaces...)
	s.cfgMu.RUnlock()
	return cp
}

func (s *Service) singleWorkspace() (string, bool) {
	ws := s.Workspaces()
	if len(ws) != 1 {
		return "", false
	}
	return ws[0], true
}

func (s *Service) validateWorkspace(cwd string) (string, error) {
	if s == nil {
		return "", errors.New("service is nil")
	}
	s.cfgMu.RLock()
	cfg := s.Cfg
	cfg.Workspaces = append([]string(nil), s.Cfg.Workspaces...)
	s.cfgMu.RUnlock()
	return cfg.ValidateWorkspace(cwd)
}

func (s *Service) protoWorkspaces() []*sidekickv1.Workspace {
	wsList := s.Workspaces()
	workspaces := make([]*sidekickv1.Workspace, 0, len(wsList))
	for _, ws := range wsList {
		workspaces = append(workspaces, &sidekickv1.Workspace{
			Cwd:  ws,
			Name: filepath.Base(ws),
		})
	}
	return workspaces
}

// RememberSessionConversation caches a resolved conversation ID for a live session
// so subsequent ListSessions calls immediately surface the binding.
func (s *Service) RememberSessionConversation(sid, convID string) {
	if s == nil || sid == "" || convID == "" {
		return
	}
	s.convCacheMu.Lock()
	if s.resolvedConv == nil {
		s.resolvedConv = make(map[string]string)
	}
	s.resolvedConv[sid] = convID
	s.convCacheMu.Unlock()
	s.invalidateSessionsCache()
}

const sessionsListCacheTTL = 500 * time.Millisecond

func (s *Service) invalidateSessionsCache() {
	if s == nil {
		return
	}
	s.sessCacheMu.Lock()
	s.sessCache = nil
	s.sessCacheAt = time.Time{}
	s.sessCacheMu.Unlock()
}

func (s *Service) rememberedSessionConversation(sid string) string {
	if s == nil || sid == "" {
		return ""
	}
	s.convCacheMu.RLock()
	id := s.resolvedConv[sid]
	s.convCacheMu.RUnlock()
	return id
}

// Close terminates managed native RPC runtime child processes.
func (s *Service) Close() {
	if s != nil && s.Runtime != nil {
		s.Runtime.CloseAll()
	}
}

func (s *Service) backends() []mux.Backend {
	var out []mux.Backend
	if s.Tmux != nil {
		out = append(out, s.Tmux)
	}
	if s.Zellij != nil {
		out = append(out, s.Zellij)
	}
	return out
}

// HelloInfo builds the bridge's Hello message describing tools and workspaces.
func (s *Service) HelloInfo(agent string, structuredHistoryFn func(string) bool) *sidekickv1.Hello {
	var quotas map[string]*sidekickv1.QuotaInfo
	if s.Runtime != nil {
		quotas = s.Runtime.ToolQuotas()
	}
	tools := make([]*sidekickv1.ToolInfo, 0, len(s.Cfg.Tools))
	for _, t := range s.Cfg.Tools {
		_, err := runtime.ResolveToolBinary(t)
		structured := false
		if structuredHistoryFn != nil {
			structured = structuredHistoryFn(t)
		}
		// A native RPC/ACP runtime streams structured messages even when the
		// provider has no on-disk history parser (opencode), so the phone can
		// use the Chat view for live sessions.
		if !structured && s.Runtime != nil && s.Runtime.Supports(t) {
			structured = true
		}
		tools = append(tools, &sidekickv1.ToolInfo{
			Name:              t,
			Installed:         err == nil,
			StructuredHistory: structured,
			Quota:             quotas[runtime.CanonicalTool(t)],
		})
	}
	workspaces := s.protoWorkspaces()
	caps := []string{"terminal", "history", "media", "files", "commands", "rpc_runtime", "session_config", "agent_defaults", "runtime_requests", "workspace_context", "open_in_nvim", "agent_references", "workspace_manage", chatIdentityCap}
	if s.Tmux != nil {
		caps = append(caps, "native_pty_v1")
	}
	return &sidekickv1.Hello{
		Agent:        agent,
		Capabilities: caps,
		Tools:        tools,
		Workspaces:   workspaces,
	}
}

// ListSessions merges live mux sessions with persisted nvim state metadata.
func (s *Service) ListSessions(ctx context.Context) ([]*sidekickv1.Session, error) {
	out := s.listSessionsRaw(ctx)
	sort.Slice(out, func(i, j int) bool {
		return out[i].LastActivityUnixMs > out[j].LastActivityUnixMs
	})
	return dedupeConversationSessions(out), nil
}

// listSessionsRaw is the undeduped session inventory: every live mux pane and
// RPC runtime session, including non-owner duplicates hidden from remote
// clients. Input routing needs it to redirect stray writes onto the owner.
func (s *Service) listSessionsRaw(ctx context.Context) []*sidekickv1.Session {
	now := time.Now()
	s.sessCacheMu.Lock()
	if s.sessCache != nil && now.Sub(s.sessCacheAt) < sessionsListCacheTTL {
		cached := append([]*sidekickv1.Session(nil), s.sessCache...)
		s.sessCacheMu.Unlock()
		return cached
	}
	if call := s.sessFlight; call != nil {
		s.sessCacheMu.Unlock()
		select {
		case <-call.done:
			return append([]*sidekickv1.Session(nil), call.res...)
		case <-ctx.Done():
			return nil
		}
	}
	call := &sessionsFetchCall{done: make(chan struct{})}
	s.sessFlight = call
	s.sessCacheMu.Unlock()

	res := s.scanSessionsRaw(ctx)

	s.sessCacheMu.Lock()
	if s.sessFlight == call {
		s.sessFlight = nil
	}
	// Only populate cache when context wasn't canceled mid-scan.
	if ctx.Err() == nil {
		s.sessCache = append([]*sidekickv1.Session(nil), res...)
		s.sessCacheAt = time.Now()
	}
	s.sessCacheMu.Unlock()
	call.res = res
	close(call.done)
	return append([]*sidekickv1.Session(nil), res...)
}

func (s *Service) scanSessionsRaw(ctx context.Context) []*sidekickv1.Session {
	var out []*sidekickv1.Session
	seen := make(map[string]bool)
	if s.Runtime != nil {
		for _, rs := range s.Runtime.List() {
			if rs != nil && !seen[rs.Id] {
				seen[rs.Id] = true
				out = append(out, rs)
			}
		}
	}
	for _, b := range s.backends() {
		sessions, err := b.List(ctx)
		if err != nil {
			continue
		}
		for _, ms := range sessions {
			if seen[ms.ID] {
				continue
			}
			seen[ms.ID] = true
			attachedLocal := ms.AttachedLocally
			if ms.AttachedCount > 0 {
				attachedLocal = ms.AttachedCount > s.remotePtyAttachCount(ms.ID)
			}
			// A mux session whose pane process exited is still attachable, but it
			// no longer runs the agent: reporting it live binds history rows to it
			// and hides the resume button behind an empty terminal.
			live := !ms.Dead
			if !live {
				chatTraceWarn("sessions.dead-pane", "sid", ms.ID, "tool", ms.Tool, "backend", ms.Backend.String())
			}
			ps := &sidekickv1.Session{
				Id:                 ms.ID,
				Tool:               ms.Tool,
				Cwd:                ms.Cwd,
				InstanceId:         ms.InstanceID,
				Backend:            ms.Backend,
				Live:               live,
				AttachedLocally:    attachedLocal,
				LastActivityUnixMs: ms.LastActivityUnixMs,
				Activity:           sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE,
			}
			var extraEventPaths []string
			if rec, ok := state.Read(s.StateDir, ms.ID); ok {
				if rec.Cwd != "" {
					ps.Cwd = rec.Cwd
				}
				ps.Title = rec.Title
				if ps.InstanceId == "" {
					ps.InstanceId = rec.InstanceID
				}
				if rec.Conversation != nil {
					ps.Conversation = &sidekickv1.Conversation{
						Id:        rec.Conversation.ID,
						Provider:  rec.Conversation.Provider,
						Resumable: rec.Conversation.Resumable,
					}
					if rec.Conversation.Data != nil {
						if ctrl, ok := rec.Conversation.Data["control"].(string); ok && ctrl != "" {
							extraEventPaths = append(extraEventPaths, siblingControlFile(ctrl, ".events.jsonl"))
						}
					}
				}
			}
			if ps.Tool == "shell" && ps.Title == "" {
				ps.Title = fmt.Sprintf("终端 · %s", shortDirLabel(ps.Cwd))
			}
			if ps.Conversation == nil || ps.Conversation.Id == "" {
				cid := resolveConvIDFromPID(ps.Tool, ms.PanePID)
				if cid == "" {
					cid = s.rememberedSessionConversation(ms.ID)
				}
				if cid != "" {
					s.RememberSessionConversation(ms.ID, cid)
					ps.Conversation = &sidekickv1.Conversation{
						Id:        cid,
						Provider:  runtime.CanonicalTool(ps.Tool),
						Resumable: true,
					}
				}
			}
			if (ps.Conversation != nil && ps.Conversation.Id != "") || len(extraEventPaths) > 0 {
				convID := ""
				if ps.Conversation != nil {
					convID = ps.Conversation.Id
				}
				act, actOk := state.ReadNativeActivityWithExtra(s.StateDir, ps.Tool, convID, extraEventPaths, time.Now())
				if actOk {
					ps.Activity = act.Activity
					ps.StatusText = act.StatusText
					ps.ActivitySinceUnixMs = act.UpdatedMs
				}
				s.enrichActivityFromTranscript(ctx, ps, act, actOk, time.Now())
			}
			out = append(out, ps)
		}
	}
	return out
}

const transcriptWorkingStaleWindow = 3 * time.Minute

// enrichActivityFromTranscript refines native hook activity using cached transcript tail state
// (e.g. upgrading generic "执行工具中…" / "正在处理…" labels to the active tool name, or reflecting
// transcript progress that occurred after the last hook event).
func (s *Service) enrichActivityFromTranscript(ctx context.Context, ps *sidekickv1.Session, act state.NativeActivity, actOk bool, now time.Time) {
	if s.History == nil || ps == nil || ps.Conversation == nil || ps.Conversation.Id == "" {
		return
	}
	msgs, _, _, _, err := s.History.GetMessagesPage(ctx, ps.Tool, ps.Conversation.Id, 0, 0, 1)
	if err != nil || len(msgs) == 0 {
		return
	}
	last := msgs[len(msgs)-1]
	if last == nil {
		return
	}
	if preview := runtime.MessageReplyPreview(last, 180); preview != "" && strings.TrimSpace(ps.LastReplyPreview) == "" {
		ps.LastReplyPreview = preview
	}
	msgAct, msgStatus := activityFromLastMessage(last, now)
	if msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_UNSPECIFIED {
		return
	}

	switch {
	case !actOk:
		if msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING ||
			msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT {
			ps.Activity = msgAct
			ps.StatusText = msgStatus
			if ps.ActivitySinceUnixMs == 0 {
				ps.ActivitySinceUnixMs = last.CreatedUnixMs
			}
		}
	case ps.Activity == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING:
		if msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE && isFinalAssistantProseMessage(last) &&
			(last.CreatedUnixMs > act.UpdatedMs ||
				(ps.StatusText == "执行工具中…" && last.CreatedUnixMs >= act.UpdatedMs-5000)) {
			// PostInvocation fires after each LLM invocation; if the transcript already ends with a
			// final prose reply (no tool calls) from that turn, the agent is idle rather than running a tool.
			ps.Activity = sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE
			ps.StatusText = ""
			if last.CreatedUnixMs > 0 {
				ps.ActivitySinceUnixMs = last.CreatedUnixMs
			}
			return
		}
		if msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT && last.CreatedUnixMs >= act.UpdatedMs {
			ps.Activity = msgAct
			ps.StatusText = msgStatus
			return
		}
		if msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING && msgStatus != "" &&
			(ps.StatusText == "" || ps.StatusText == "正在处理…" || ps.StatusText == "执行工具中…") {
			ps.StatusText = msgStatus
		}
	case ps.Activity == sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE:
		if last.CreatedUnixMs > act.UpdatedMs &&
			(msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING ||
				msgAct == sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT) {
			ps.Activity = msgAct
			ps.StatusText = msgStatus
			ps.ActivitySinceUnixMs = last.CreatedUnixMs
		}
	}
}

func isFinalAssistantProseMessage(m *sidekickv1.Message) bool {
	if m == nil || m.GetRole() != sidekickv1.Role_ROLE_ASSISTANT {
		return false
	}
	var hasText bool
	for _, p := range m.GetParts() {
		if p.GetToolCall() != nil {
			return false
		}
		if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.GetText()) != "" {
			hasText = true
		}
	}
	return hasText
}

func activityFromLastMessage(m *sidekickv1.Message, now time.Time) (sidekickv1.SessionActivity, string) {
	if m == nil {
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_UNSPECIFIED, ""
	}
	fresh := m.CreatedUnixMs <= 0 || now.Sub(time.UnixMilli(m.CreatedUnixMs)) <= transcriptWorkingStaleWindow
	switch m.GetRole() {
	case sidekickv1.Role_ROLE_USER:
		if !fresh {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, ""
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "思考中…"
	case sidekickv1.Role_ROLE_TOOL:
		if !fresh {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, ""
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "思考下一步…"
	case sidekickv1.Role_ROLE_ASSISTANT:
		var hasText, hasThinking bool
		for _, p := range m.GetParts() {
			if tc := p.GetToolCall(); tc != nil {
				n := strings.ToLower(strings.TrimSpace(tc.GetName()))
				if n == "ask_user_question" || n == "askuserquestion" || n == "ask_question" {
					return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT, "等待你的选择"
				}
				if tc.GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING ||
					tc.GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING {
					if !fresh {
						return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, ""
					}
					if name := strings.TrimSpace(tc.GetName()); name != "" {
						return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "正在运行 " + name + "…"
					}
					return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "执行工具中…"
				}
			}
			if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.GetText()) != "" {
				hasText = true
			}
			if th := p.GetThinking(); th != nil && strings.TrimSpace(th.GetText()) != "" {
				hasThinking = true
			}
		}
		if !hasText && hasThinking && fresh {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "思考中…"
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, ""
	default:
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_UNSPECIFIED, ""
	}
}

// ResolveStreamTarget maps an addressed session onto the session that actually
// owns its conversation, plus the conversation id and how the binding was
// obtained.
//
// Subscribe, message replay, live watch, input and presence must all agree on
// this target. Before it existed, Subscribe resolved through the de-duplicated
// list (where a hidden duplicate simply does not exist, so the stream never
// bound) while Input resolved through the raw list and redirected to the owner:
// the phone typed into session A and the reply arrived on session B.
//
// Callers keep addressing events with the session id the client asked for — the
// phone drops events whose session_id differs from the one it subscribed to —
// and use the canonical id only to pick the runtime session / transcript.
func (s *Service) ResolveStreamTarget(ctx context.Context, sessionID string) (canonical string, convID string, source string) {
	if s == nil || sessionID == "" {
		return sessionID, "", "invalid"
	}
	if s.Runtime != nil && s.Runtime.Get(sessionID) != nil {
		convID := ""
		if snap := s.Runtime.Get(sessionID).ProtoSession(); snap != nil {
			convID = snap.GetConversation().GetId()
		}
		return sessionID, convID, "rpc"
	}
	raw := s.listSessionsRaw(ctx)
	var target *sidekickv1.Session
	for _, sess := range raw {
		if sess.GetId() == sessionID {
			target = sess
			break
		}
	}
	if target == nil {
		return sessionID, "", "unknown-session"
	}
	owner := s.resolveInputTarget(ctx, sessionID)
	if owner != sessionID {
		for _, sess := range raw {
			if sess.GetId() == owner {
				return owner, sess.GetConversation().GetId(), "dedupe-owner"
			}
		}
	}
	if conv := target.GetConversation(); conv != nil {
		return sessionID, conv.GetId(), "session-record"
	}
	if cid := s.rememberedSessionConversation(sessionID); cid != "" {
		return sessionID, cid, "sticky-cache"
	}
	return sessionID, "", "unbound"
}

// resolveInputTarget maps an addressed session onto its conversation owner when
// duplicates exist. Phones normally only see owner sessions, but a subscribe or
// input pipeline started before ownership settled (or a client holding a stale
// session list) can still address a hidden duplicate; writing into it would
// land keystrokes in the instance nobody watches.
func (s *Service) resolveInputTarget(ctx context.Context, sessionID string) string {
	if s.Runtime != nil && s.Runtime.Get(sessionID) != nil {
		return sessionID
	}
	raw := s.listSessionsRaw(ctx)
	var target *sidekickv1.Session
	for _, sess := range raw {
		if sess.GetId() == sessionID {
			target = sess
			break
		}
	}
	if target == nil || target.GetConversation() == nil || target.GetConversation().GetId() == "" {
		return sessionID
	}
	best := target
	for _, sess := range raw {
		conv := sess.GetConversation()
		if conv == nil || conv.GetId() != target.GetConversation().GetId() {
			continue
		}
		toolA, toolB := sess.GetTool(), target.GetTool()
		if cp := conv.GetProvider(); cp != "" {
			toolA = cp
		}
		if tp := target.GetConversation().GetProvider(); tp != "" {
			toolB = tp
		}
		if runtime.CanonicalTool(toolA) != runtime.CanonicalTool(toolB) {
			continue
		}
		if ownerScore(sess) > ownerScore(best) {
			best = sess
		}
	}
	return best.GetId()
}

// dedupeConversationSessions collapses duplicate live sessions that share one
// provider conversation. Duplicates should never exist — resume spawns are
// serialized by the cross-process writer flock — but legacy panes and manual
// terminal resumes can still produce them, and exposing every copy to the
// phone is what made chat input route into whichever instance the user was
// not looking at. The hidden duplicates keep running untouched locally; they
// are only absent from remote listings, and input addressed to them is
// rerouted to the owner (see ownerlessConversationReroute).
//
// Owner priority: RPC runtime sessions win (the agent itself confirmed the
// conversation during handshake), then locally attached mux sessions (the
// user is looking at that one), then most recent activity.
func dedupeConversationSessions(sessions []*sidekickv1.Session) []*sidekickv1.Session {
	type convKey struct {
		tool string
		conv string
	}
	groups := make(map[convKey][]int)
	for i, sess := range sessions {
		conv := sess.GetConversation()
		if conv == nil || conv.GetId() == "" {
			continue
		}
		tool := sess.GetTool()
		if cp := conv.GetProvider(); cp != "" {
			tool = cp
		}
		k := convKey{tool: runtime.CanonicalTool(tool), conv: conv.GetId()}
		groups[k] = append(groups[k], i)
	}
	drop := make(map[int]bool)
	for _, idxs := range groups {
		if len(idxs) < 2 {
			continue
		}
		owner := idxs[0]
		for _, idx := range idxs[1:] {
			if ownerScore(sessions[idx]) > ownerScore(sessions[owner]) {
				owner = idx
			}
		}
		for _, idx := range idxs {
			if idx != owner {
				drop[idx] = true
			}
		}
	}
	if len(drop) == 0 {
		return sessions
	}
	out := make([]*sidekickv1.Session, 0, len(sessions)-len(drop))
	for i, sess := range sessions {
		if !drop[i] {
			out = append(out, sess)
		}
	}
	return out
}

func ownerScore(sess *sidekickv1.Session) int {
	score := 0
	// Liveness outranks every structural signal: a closed session keeps its
	// RPC backend and recent activity, so without this term a crashed runtime
	// session wins ownership over a healthy mux pane and routing follows it
	// into a dead chat.
	if sess.GetLive() {
		score += 1 << 50
	}
	if sess.GetBackend() == sidekickv1.Backend_BACKEND_RPC {
		score += 1 << 40
	}
	if sess.GetAttachedLocally() {
		score += 1 << 30
	}
	// Recency breaks remaining ties; clamp into the low bits so it can never
	// outweigh the structural signals above. Epoch seconds need ~31 bits today,
	// so scale to 4-second granularity — that fits in 29 bits until the 22nd
	// century while preserving ordering for any realistic tie.
	act := sess.GetLastActivityUnixMs() / 1000 / 4
	if act > 0 && act < 1<<29 {
		score += int(act)
	}
	return score
}

// conversationBusy reports whether the session currently has a turn in flight.
//
// Switching transport (terminal <-> streaming) is a process hand-over: the agent
// is killed and a new one launches. Doing that mid-turn silently discards the
// user's request, which reads as "the conversation got aborted". A running turn
// therefore refuses the switch; the user retries once it finishes.
func (s *Service) conversationBusy(ctx context.Context, sessionID string) bool {
	if sessionID == "" {
		return false
	}
	if s.Runtime != nil {
		if rtSess := s.Runtime.Get(sessionID); rtSess != nil {
			cfg := rtSess.Config()
			return cfg != nil && cfg.GetIsRunning()
		}
	}
	for _, live := range s.listSessionsRaw(ctx) {
		if live.GetId() != sessionID {
			continue
		}
		return live.GetActivity() == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING ||
			live.GetActivity() == sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_APPROVAL ||
			live.GetActivity() == sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT
	}
	return false
}

// findSessionBackend resolves the backend that hosts sessionID.
func (s *Service) findSessionBackend(ctx context.Context, id string) (mux.Backend, *mux.Session, error) {
	if _, ok := sid.Parse(id); !ok {
		return nil, nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "invalid session id", nil)
	}
	for _, b := range s.backends() {
		list, err := b.List(ctx)
		if err != nil {
			continue
		}
		for i := range list {
			if list[i].ID == id {
				return b, &list[i], nil
			}
		}
	}
	return nil, nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "session not found", mux.ErrNotFound)
}

func (s *Service) auditAction(deviceID, action, sessionID string, nbytes int, detail string, allowed bool, reason string) {
	var hash string
	if detail != "" {
		hash = audit.HashDetail(detail)
	}
	_ = s.Audit.Append(audit.Record{
		DeviceID:   deviceID,
		Action:     action,
		SessionID:  sessionID,
		Bytes:      nbytes,
		DetailHash: hash,
		Allowed:    allowed,
		Reason:     reason,
	})
}

// StartSession validates tool & workspace, runs remote.lua, and starts a tmux session.
// Mutating and expensive, so it executes through the operation registry: retries
// that arrive while the first launch is still running share that execution, and
// retries of a resume that completed moments ago replay the recorded session
// instead of launching a duplicate agent. New (non-resume) sessions only share
// in-flight executions — once completed, deliberately starting a second session
// in the same directory remains possible.
func (s *Service) StartSession(ctx context.Context, deviceID, tool, cwd, resumeConvID, instanceID string, attachExisting ...bool) (*sidekickv1.Session, error) {
	attach := len(attachExisting) > 0 && attachExisting[0]
	return s.StartSessionWithOptions(ctx, deviceID, &sidekickv1.StartSessionRequest{
		Tool:                 tool,
		Cwd:                  cwd,
		ResumeConversationId: resumeConvID,
		AttachExisting:       attach,
	}, instanceID)
}

// StartSessionWithOptions launches or resumes a session with optional mux/PTY preference and initial dimensions.
func (s *Service) StartSessionWithOptions(ctx context.Context, deviceID string, req *sidekickv1.StartSessionRequest, instanceID string) (*sidekickv1.Session, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "start_session request required", nil)
	}
	tool := strings.TrimSpace(req.GetTool())
	cwd := strings.TrimSpace(req.GetCwd())
	resumeConvID := strings.TrimSpace(req.GetResumeConversationId())
	attach := req.GetAttachExisting()
	preferMux := req.GetPreferMux()
	cols := req.GetCols()
	rows := req.GetRows()
	resume := resumeConvID != ""
	var key string
	var ttl time.Duration
	if resume {
		key = resumeOpKey(tool, cwd, resumeConvID, attach, preferMux)
		if attach {
			ttl = 2 * time.Minute
		}
	} else {
		key = fmt.Sprintf("start-new\x00%s\x00%s\x00%t", tool, cwd, preferMux)
	}

	launch := func(ctx context.Context) (any, error) {
		sess, err := s.startSession(ctx, deviceID, tool, cwd, resumeConvID, instanceID, attach, preferMux, cols, rows)
		if err != nil {
			return nil, err
		}
		s.invalidateSessionsCache()
		if s.History != nil {
			s.History.InvalidateListCache()
		}
		return &sessionResultHolder{id: sess.GetId(), value: sess}, nil
	}

	// A cached success can outlive the session it names: the agent exits, but
	// nothing invalidates the entry because only an explicit stop does. Replaying
	// it would open the phone on a dead chat and hide the resume button. One
	// re-run is enough; the second result is whatever the launch really returned.
	for attempt := 0; ; attempt++ {
		res, err := s.ops.do(ctx, key, ttl, launch)
		if err != nil {
			return nil, err
		}
		sess := res.(*sessionResultHolder).value.(*sidekickv1.Session)
		if sess.GetLive() || attempt > 0 {
			return sess, nil
		}
		chatTrace("resume.replay-stale",
			"tool", tool, "conv", resumeConvID, "sid", sess.GetId(), "attempt", attempt)
		s.ops.invalidateSession(sess.GetId())
	}
}

// resumeOpKey is the semantic operation key for a resume request: retries of
// the same conversation share one execution and one cached success.
func resumeOpKey(tool, cwd, resumeConvID string, attach, preferMux bool) string {
	return fmt.Sprintf("start-resume\x00%s\x00%s\x00%s\x00%t\x00%t", tool, cwd, resumeConvID, attach, preferMux)
}

func (s *Service) startSession(ctx context.Context, deviceID, tool, cwd, resumeConvID, instanceID string, attachExisting, preferMux bool, cols, rows uint32) (*sidekickv1.Session, error) {
	if tool == "shell" {
		resolvedCwd, err := s.validateWorkspace(cwd)
		if err != nil {
			s.auditAction(deviceID, "start", "", 0, cwd, false, err.Error())
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, err.Error(), err)
		}
		return s.startShellSession(ctx, deviceID, resolvedCwd, cols, rows)
	}
	if !s.Cfg.ValidateTool(tool) {
		s.auditAction(deviceID, "start", "", 0, tool, false, "tool not allowed")
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	resolvedCwd, err := s.validateWorkspace(cwd)
	if err != nil {
		s.auditAction(deviceID, "start", "", 0, cwd, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, err.Error(), err)
	}
	if attachExisting && strings.TrimSpace(resumeConvID) != "" {
		// The conversation may already be owned by a live session on another
		// backend — most commonly a mux window the local nvim instance opened.
		// Attaching that session beats both duplicating the conversation and
		// failing on provider-level single-writer locks (e.g. devin's
		// "already open in another process").
		if owner := s.findConversationOwner(ctx, tool, strings.TrimSpace(resumeConvID)); owner != nil {
			chatTrace("resume.attach-owner",
				"tool", tool, "conv", shortID(resumeConvID), "sid", owner.Session.GetId(),
				"backend", owner.Backend.String(), "live", owner.Session.GetLive())
			s.auditAction(deviceID, "start", owner.Session.GetId(), 0, tool+":attach:"+owner.Backend.String(), true, "")
			return owner.Session, nil
		}
		chatTrace("resume.no-owner", "tool", tool, "conv", shortID(resumeConvID),
			"writer", writerlock.Status(s.StateDir, tool, strings.TrimSpace(resumeConvID)))
		// No discoverable owner, but the cross-process writer flock may still be
		// held — by a mux pane whose conversation binding never persisted, or a
		// terminal-mode session inside another nvim. Spawning now would either
		// duplicate the writer or die instantly on the flock wrap; fail early
		// with an actionable message instead.
		switch writerlock.Status(s.StateDir, tool, strings.TrimSpace(resumeConvID)) {
		case "active":
			chatTraceWarn("resume.writer-lock", "tool", tool, "conv", shortID(resumeConvID), "status", "active")
			s.auditAction(deviceID, "start", "", 0, tool+":writer-lock", false, "active_writer")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE,
				"conversation already has an active writer in another session; attach to it or stop it first", nil)
		case "unknown":
			chatTraceWarn("resume.writer-lock", "tool", tool, "conv", shortID(resumeConvID), "status", "unknown")
			s.auditAction(deviceID, "start", "", 0, tool+":writer-lock", false, "writer_unknown")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE,
				"conversation writer state could not be confirmed; not starting a duplicate resume", nil)
		}
	}
	if !preferMux && s.Runtime != nil && s.Runtime.Supports(tool) {
		if !attachExisting && strings.TrimSpace(resumeConvID) != "" {
			if owner := s.findConversationOwner(ctx, tool, strings.TrimSpace(resumeConvID)); owner != nil {
				if owner.Backend == sidekickv1.Backend_BACKEND_RPC {
					// Already running in native RPC mode: return idempotently instead of restarting.
					chatTrace("resume.takeover-rpc-idempotent", "tool", tool, "conv", shortID(resumeConvID), "sid", owner.Session.GetId())
					return owner.Session, nil
				}
				// Switching from tmux/mux back to native RPC: cleanly stop the mux owner and wait
				// for writer locks to clear, then launch a fresh RPC instance id. That kills the
				// running TUI, so a busy conversation is left alone rather than silently aborted.
				if s.conversationBusy(ctx, owner.Session.GetId()) {
					chatTrace("resume.takeover-refused", "tool", tool, "conv", shortID(resumeConvID), "sid", owner.Session.GetId(), "reason", "turn-running")
					s.auditAction(deviceID, "start", owner.Session.GetId(), 0, tool+":takeover", false, "turn_running")
					return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE,
						"会话正在运行，等本轮结束后再切换流式（切换会重启 agent 进程）", nil)
				}
				_ = s.StopSession(ctx, deviceID, owner.Session.GetId())
				s.waitWriterLockReleased(ctx, tool, resumeConvID)
				if instanceID == "" {
					instanceID = randomInstanceHex()
				}
			}
		}
		chatTrace("resume.spawn-rpc", "tool", tool, "conv", shortID(resumeConvID),
			"cwd", resolvedCwd, "instance", instanceID)
		rtSess, rErr := s.Runtime.Start(ctx, tool, resolvedCwd, resumeConvID, instanceID)
		if rErr != nil {
			chatTraceWarn("resume.spawn-rpc-failed", "tool", tool, "conv", shortID(resumeConvID), "err", rErr.Error())
			s.auditAction(deviceID, "start", "", 0, tool, false, rErr.Error())
			if strings.TrimSpace(resumeConvID) != "" {
				// Remote errors intentionally carry only Message, not Err; resume failures
				// such as "already open in another process" are actionable user-facing
				// state, so expose the agent's detail without duplicating it in local logs.
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "native rpc runtime failed: "+rErr.Error(), nil)
			}
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "native rpc runtime failed", rErr)
		}
		s.auditAction(deviceID, "start", rtSess.ID(), 0, tool+":"+resolvedCwd, true, "")
		return rtSess.ProtoSession(), nil
	}
	return s.startMuxSession(ctx, deviceID, tool, resolvedCwd, resumeConvID, instanceID, cols, rows)
}

func (s *Service) startMuxSession(ctx context.Context, deviceID, tool, resolvedCwd, resumeConvID, instanceID string, cols, rows uint32) (*sidekickv1.Session, error) {
	if s.Tmux == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "tmux backend unavailable", mux.ErrUnsupported)
	}

	spec, err := s.Launcher.Prepare(ctx, tool, resolvedCwd, resumeConvID, instanceID)
	if err != nil {
		s.auditAction(deviceID, "start", "", 0, tool+":"+resolvedCwd, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "launch helper failed", err)
	}

	var initCols, initRows uint32
	if cols > 0 && rows > 0 {
		initCols, initRows = clampPtyDimensions(cols, rows)
	}
	ms, err := s.Tmux.Start(ctx, mux.StartSpec{
		SID:      spec.SID,
		Cwd:      spec.Cwd,
		Cmd:      spec.Cmd,
		Env:      spec.Env,
		MuxFocus: spec.MuxFocus,
		Cols:     initCols,
		Rows:     initRows,
	})
	if err != nil {
		_ = s.Launcher.Cleanup(context.Background(), spec.SID)
		s.auditAction(deviceID, "start", spec.SID, 0, tool, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, "failed to start mux session", err)
	}

	s.auditAction(deviceID, "start", spec.SID, 0, tool+":"+spec.Cwd, true, "")
	out := &sidekickv1.Session{
		Id:                 spec.SID,
		Tool:               tool,
		Cwd:                spec.Cwd,
		InstanceId:         spec.InstanceID,
		Backend:            ms.Backend,
		Live:               true,
		AttachedLocally:    ms.AttachedLocally,
		LastActivityUnixMs: ms.LastActivityUnixMs,
	}
	if spec.Conversation != nil {
		out.Conversation = &sidekickv1.Conversation{
			Id:        spec.Conversation.ID,
			Provider:  spec.Conversation.Provider,
			Resumable: spec.Conversation.Resumable,
		}
	}
	return out, nil
}

// Capture grabs a full terminal screen snapshot for sessionID.
func (s *Service) Capture(ctx context.Context, sessionID string, lines int) (mux.ScreenCapture, error) {
	b, ms, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		return mux.ScreenCapture{}, err
	}
	if lines <= 0 {
		lines = s.Cfg.MuxDumpLines
	}
	if tm, ok := b.(*mux.Tmux); ok && ms != nil && ms.PaneID != "" {
		capture, err := tm.CapturePane(ctx, ms.PaneID, lines, true)
		if err != nil {
			return mux.ScreenCapture{}, mapMuxErr(err)
		}
		return capture, nil
	}
	capture, err := b.Capture(ctx, sessionID, lines)
	if err != nil {
		return mux.ScreenCapture{}, mapMuxErr(err)
	}
	return capture, nil
}

// CaptureStreamFast grabs a terminal screen snapshot using a previously resolved
// tmux paneID when available to avoid spawning 5 subprocesses per poll tick.
func (s *Service) CaptureStreamFast(ctx context.Context, sessionID string, lines int, includeSize bool, cachedPaneID string) (mux.ScreenCapture, string, error) {
	if lines <= 0 {
		lines = s.Cfg.MuxDumpLines
	}
	if cachedPaneID != "" {
		if tm, ok := s.Tmux.(*mux.Tmux); ok {
			capture, err := tm.CapturePane(ctx, cachedPaneID, lines, includeSize)
			if err == nil {
				return capture, cachedPaneID, nil
			}
			// Pane ID may have rotated or session exited; fall back to full lookup once.
		}
	}
	b, ms, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		return mux.ScreenCapture{}, "", err
	}
	if tm, ok := b.(*mux.Tmux); ok && ms != nil && ms.PaneID != "" {
		capture, cerr := tm.CapturePane(ctx, ms.PaneID, lines, includeSize)
		if cerr != nil {
			return mux.ScreenCapture{}, "", mapMuxErr(cerr)
		}
		return capture, ms.PaneID, nil
	}
	capture, cerr := b.Capture(ctx, sessionID, lines)
	if cerr != nil {
		return mux.ScreenCapture{}, "", mapMuxErr(cerr)
	}
	return capture, "", nil
}

// Hold the reservation through the entire operation, not the mutex. A phone
// can still answer an approval while a prompt is waiting for that answer.
func (s *Service) reserveRPC(id string, handoff bool) (func(), error) {
	s.rpcMu.Lock()
	defer s.rpcMu.Unlock()
	n := s.rpcWriters[id]
	if n < 0 || (handoff && n != 0) {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "会话正在处理输入或移交，请稍后再试", nil)
	}
	if s.rpcWriters == nil {
		s.rpcWriters = make(map[string]int)
	}
	if handoff {
		s.rpcWriters[id] = -1
	} else {
		s.rpcWriters[id] = n + 1
	}
	return func() {
		s.rpcMu.Lock()
		defer s.rpcMu.Unlock()
		if s.rpcWriters[id] <= 1 {
			delete(s.rpcWriters, id)
		} else {
			s.rpcWriters[id]--
		}
	}, nil
}

// Input pastes text (and optional Enter) into sessionID.
func (s *Service) Input(ctx context.Context, deviceID, sessionID, text string, submit bool) error {
	_, err := s.InputTo(ctx, deviceID, sessionID, text, submit)
	return err
}

// InputTo is Input that also reports the session the text actually went to.
// The caller needs it for logging and for anything that must follow the write
// (presence, "thinking" draft) instead of the addressed session.
func (s *Service) InputTo(ctx context.Context, deviceID, sessionID, text string, submit bool) (string, error) {
	if owner := s.resolveInputTarget(ctx, sessionID); owner != sessionID {
		s.auditAction(deviceID, "input", sessionID, 0, "rerouted to owner "+owner, true, "")
		chatTrace("input.redirect",
			"requested", shortID(sessionID),
			"owner", shortID(owner),
			"submit", submit,
		)
		sessionID = owner
	}
	release, gateErr := s.reserveRPC(sessionID, false)
	if gateErr != nil {
		return sessionID, gateErr
	}
	defer release()
	if len(text) > s.Cfg.MaxInputBytes {
		s.auditAction(deviceID, "input", sessionID, len(text), text, false, "max_input_bytes exceeded")
		return sessionID, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "input exceeds max_input_bytes", nil)
	}
	// Normalize bare slash commands with accidental trailing spaces (e.g. "/model " -> "/model")
	// when submitting, so TUIs like Pi open their interactive dialog instead of triggering
	// inline argument autocomplete that swallows Enter.
	if submit {
		if trimmed := strings.TrimSpace(text); strings.HasPrefix(trimmed, "/") && !strings.ContainsAny(trimmed, " \t\r\n") {
			text = trimmed
		}
	}
	if s.Runtime != nil {
		if rtSess := s.Runtime.Get(sessionID); rtSess != nil {
			if !s.Cfg.ValidateTool(rtSess.Tool()) {
				s.auditAction(deviceID, "input", sessionID, len(text), text, false, "tool not allowed")
				return sessionID, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
			}
			if submit {
				if err := rtSess.SendPrompt(ctx, text); err != nil {
					s.auditAction(deviceID, "input", sessionID, len(text), text, false, err.Error())
					return sessionID, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
				}
			}
			s.auditAction(deviceID, "input", sessionID, len(text), text, true, "")
			return sessionID, nil
		}
	}
	b, ms, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		s.auditAction(deviceID, "input", sessionID, len(text), text, false, err.Error())
		return sessionID, err
	}
	if !s.Cfg.ValidateTool(ms.Tool) {
		s.auditAction(deviceID, "input", sessionID, len(text), text, false, "tool not allowed")
		return sessionID, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	muxFocus := ms.Tool == "gemini"
	if err := b.Input(ctx, sessionID, text, submit, muxFocus); err != nil {
		s.auditAction(deviceID, "input", sessionID, len(text), text, false, err.Error())
		return sessionID, mapMuxErr(err)
	}
	s.auditAction(deviceID, "input", sessionID, len(text), text, true, "")
	return sessionID, nil
}

// Keys sends allowlisted special keys to sessionID.
func (s *Service) Keys(ctx context.Context, deviceID, sessionID string, keys []sidekickv1.Key) error {
	if owner := s.resolveInputTarget(ctx, sessionID); owner != sessionID {
		s.auditAction(deviceID, "keys", sessionID, 0, "rerouted to owner "+owner, true, "")
		sessionID = owner
	}
	detail := keysSummary(keys)
	b, ms, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		s.auditAction(deviceID, "keys", sessionID, len(keys), detail, false, err.Error())
		return err
	}
	if !s.Cfg.ValidateTool(ms.Tool) {
		s.auditAction(deviceID, "keys", sessionID, len(keys), detail, false, "tool not allowed")
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	if err := b.Keys(ctx, sessionID, keys); err != nil {
		s.auditAction(deviceID, "keys", sessionID, len(keys), detail, false, err.Error())
		return mapMuxErr(err)
	}
	s.auditAction(deviceID, "keys", sessionID, len(keys), detail, true, "")
	return nil
}

// StopSession terminates the RPC runtime or mux session.
func (s *Service) StopSession(ctx context.Context, deviceID, sessionID string) error {
	if s.Runtime != nil && s.Runtime.Get(sessionID) != nil {
		if err := s.Runtime.Stop(ctx, sessionID); err != nil {
			s.auditAction(deviceID, "stop", sessionID, 0, "", false, err.Error())
			return newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
		}
		s.auditAction(deviceID, "stop", sessionID, 0, "", true, "")
		s.ops.invalidateSession(sessionID)
		s.invalidateSessionsCache()
		if s.History != nil {
			s.History.InvalidateListCache()
		}
		return nil
	}
	b, _, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		s.auditAction(deviceID, "stop", sessionID, 0, "", false, err.Error())
		return err
	}
	if err := b.Stop(ctx, sessionID); err != nil {
		s.auditAction(deviceID, "stop", sessionID, 0, "", false, err.Error())
		return mapMuxErr(err)
	}
	s.auditAction(deviceID, "stop", sessionID, 0, "", true, "")
	s.ops.invalidateSession(sessionID)
	s.invalidateSessionsCache()
	if s.History != nil {
		s.History.InvalidateListCache()
	}
	return nil
}

// liveConvToSid indexes "<tool>:<conversation>" -> session id for sessions whose
// agent is actually running. Sessions that merely still exist in a mux pane or
// in the runtime registry after their agent exited must not be indexed: the
// phone treats a bound history row as "open this live session" and never asks
// for a resume, so a stale binding is exactly the session that cannot reopen.
func liveConvToSid(sessions []*sidekickv1.Session) map[string]string {
	out := make(map[string]string, len(sessions))
	for _, ls := range sessions {
		if ls == nil || !ls.GetLive() {
			continue
		}
		conv := ls.GetConversation()
		if conv == nil || conv.GetId() == "" {
			continue
		}
		out[ls.GetTool()+":"+conv.GetId()] = ls.GetId()
	}
	return out
}

// ListHistory returns stored conversations filtered by tool/cwd and linked to live sessions.
func (s *Service) ListHistory(ctx context.Context, tool, cwd string, limit uint32, pageToken string) ([]*sidekickv1.HistoryEntry, string, error) {
	if s.History == nil {
		return nil, "", nil
	}
	entries, next, err := s.History.ListHistory(ctx, tool, cwd, limit, pageToken)
	if err != nil {
		return nil, "", err
	}
	live, _ := s.ListSessions(ctx)
	convToSid := liveConvToSid(live)
	for _, e := range entries {
		if e.Conversation == nil {
			continue
		}
		if sidVal, ok := convToSid[e.Tool+":"+e.Conversation.Id]; ok {
			e.SessionId = sidVal
			chatTraceDebug("history.bind-live", "tool", e.Tool, "conv", shortID(e.Conversation.Id), "sid", sidVal)
		} else {
			e.SessionId = ""
			chatTraceDebug("history.bind-resume", "tool", e.Tool, "conv", shortID(e.Conversation.Id))
		}
	}
	return entries, next, nil
}

// GetMessages returns normalized messages for tool/convID after afterSeq.
func (s *Service) GetMessages(ctx context.Context, tool, convID string, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	return s.GetMessagesBefore(ctx, tool, convID, afterSeq, 0, limit)
}

// GetMessagesBefore is GetMessages with the backward cursor. beforeSeq > 0 asks for the newest
// messages older than that seq, which lets a client load only the tail of a long transcript on
// first paint instead of pulling every message before it can render anything.
func (s *Service) GetMessagesBefore(ctx context.Context, tool, convID string, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, more, _, err := s.GetMessagesPage(ctx, tool, convID, afterSeq, beforeSeq, limit)
	return msgs, more, err
}

// GetMessagesPage resolves the requested message window plus the transcript's latest
// sequence number in a single lookup, avoiding duplicate Find/parse passes and false
// reset detection on conversations exceeding 500 messages.
func (s *Service) GetMessagesPage(ctx context.Context, tool, convID string, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, uint64, error) {
	if !s.Cfg.ValidateTool(tool) {
		return nil, false, 0, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	if s.Runtime != nil {
		if rtSess := s.Runtime.FindByConversation(tool, convID); rtSess != nil {
			memMsgs, more, latestSeq := rtSess.MessagesPage(afterSeq, beforeSeq, limit)
			if latestSeq > 0 {
				if s.Media != nil && len(memMsgs) > 0 {
					memMsgs = s.Media.EnrichMessages(rtSess.Cwd(), memMsgs)
				}
				return stampConversation(memMsgs, convID), more, latestSeq, nil
			}
		}
	}
	if s.History == nil {
		return nil, false, 0, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "history registry unavailable", nil)
	}
	if !s.History.SupportsStructured(tool) {
		return nil, false, 0, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "tool does not support structured history", nil)
	}
	msgs, more, latestSeq, convCwd, err := s.History.GetMessagesPage(ctx, tool, convID, afterSeq, beforeSeq, limit)
	if err != nil {
		if errors.Is(err, history.ErrNotFound) {
			return nil, false, 0, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, err.Error(), err)
		}
		return nil, false, 0, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
	}
	if s.Media != nil && len(msgs) > 0 {
		if convCwd == "" {
			convCwd = s.conversationCwd(ctx, tool, convID)
		}
		msgs = s.Media.EnrichMessages(convCwd, msgs)
	}
	return stampConversation(msgs, convID), more, latestSeq, nil
}

// stampConversation tags every returned message with the conversation it was
// fetched for. The phone caches rows per conversation and can otherwise not
// tell a late page from the right transcript.
func stampConversation(msgs []*sidekickv1.Message, convID string) []*sidekickv1.Message {
	for _, m := range msgs {
		if m != nil && m.ConversationId == "" {
			m.ConversationId = convID
		}
	}
	return msgs
}

// GetMedia returns one chunk of cached image bytes for mediaID.
func (s *Service) GetMedia(deviceID, mediaID string, offset uint64, limit uint32) (*sidekickv1.GetMediaResponse, error) {
	if s.Media == nil {
		s.auditAction(deviceID, "get_media", mediaID, 0, "", false, "media store unavailable")
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "media store unavailable", nil)
	}
	resp, err := s.Media.GetChunk(mediaID, offset, limit)
	if err != nil {
		s.auditAction(deviceID, "get_media", mediaID, 0, "", false, err.Error())
		return nil, err
	}
	s.auditAction(deviceID, "get_media", mediaID, len(resp.Data), "", true, "")
	return resp, nil
}

func (s *Service) conversationCwd(ctx context.Context, tool, convID string) string {
	if h, _, err := s.History.Find(ctx, tool, convID); err == nil && h.Cwd != "" {
		return h.Cwd
	}
	if sessions, err := s.ListSessions(ctx); err == nil {
		for _, ls := range sessions {
			if ls.Conversation != nil && ls.Conversation.Id == convID && ls.Cwd != "" {
				return ls.Cwd
			}
		}
	}
	return ""
}

func keysSummary(keys []sidekickv1.Key) string {
	names := make([]string, len(keys))
	for i, k := range keys {
		names[i] = k.String()
	}
	return strings.Join(names, ",")
}

func mapMuxErr(err error) error {
	switch {
	case errors.Is(err, mux.ErrNotFound):
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, err.Error(), err)
	case errors.Is(err, mux.ErrUnsupported):
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, err.Error(), err)
	case errors.Is(err, mux.ErrInvalidKey):
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, err.Error(), err)
	default:
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
	}
}
