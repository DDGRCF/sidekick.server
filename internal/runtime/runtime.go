// Package runtime manages native structured RPC agent processes (pi --mode rpc,
// codex app-server, claude stream-json control, antigravity/devin ACP) as a
// first-class alternative to PTY/tmux screen scraping.
package runtime

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"fmt"
	"os/exec"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/history"
	"github.com/DDGRCF/sidekick.server/internal/sid"
)

// Event is one structured update emitted by a native RPC agent Session.
type Event struct {
	Message *sidekickv1.Message
	Draft   *sidekickv1.StreamingDraft
	Config  *sidekickv1.SessionConfig
	Request *sidekickv1.RuntimeRequest
	Updated *sidekickv1.Session
	Closed  *sidekickv1.SessionClosed
	Reset   bool
}

// Session represents one running native RPC agent process bound to a workspace.
type Session interface {
	ID() string
	Tool() string
	Cwd() string
	ProtoSession() *sidekickv1.Session
	Config() *sidekickv1.SessionConfig
	SetConfig(ctx context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error)
	SendPrompt(ctx context.Context, text string) error
	Compact(ctx context.Context, instructions string) error
	Interrupt(ctx context.Context) error
	RespondRequest(ctx context.Context, req *sidekickv1.RespondRuntimeRequest) error
	Messages(afterSeq uint64, limit uint32) []*sidekickv1.Message
	MessagesPage(afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, uint64)
	PendingRequests() []*sidekickv1.RuntimeRequest
	LatestUserSeq() uint64
	SubscribeWindow(ctx context.Context, afterSeq uint64, tail uint32, notifyOnly bool) <-chan Event
	Close() error
}

// CommandFactory overrides process creation in tests.
type CommandFactory func(ctx context.Context, tool, cwd string, args []string, extraEnv map[string]string) (*exec.Cmd, error)

// StartSpec captures normalized launch parameters for starting a runtime Session.
type StartSpec struct {
	SID                string
	Tool               string
	Cwd                string
	InstanceID         string
	ResumeConvID       string
	ResumePath         string
	InitialMessages    []*sidekickv1.Message
	StateDir           string
	DefaultRuntimeMode sidekickv1.RuntimeMode
	// DefaultThinkingLevel is the effort a fresh session should start with; empty defers to the
	// agent's own config or whatever its RPC reports during the handshake.
	DefaultThinkingLevel string
	CmdFactory           CommandFactory
}

// Manager coordinates active native RPC agent sessions across all 5 tools.
type Manager struct {
	stateDir           string
	history            *history.Registry
	cmdFactory         CommandFactory
	defaultRuntimeMode string
	toolRuntimeModes   map[string]string
	defaultThinking    string
	toolThinking       map[string]string
	agentDefault       func(string) AgentDefault

	mu       sync.RWMutex
	sessions map[string]Session

	quotaMu        sync.RWMutex
	lastCodexProbe time.Time
	quotas         map[string]*sidekickv1.QuotaInfo

	resumeMu   sync.Mutex
	resumeLock map[string]*sync.Mutex
}

// NewManager creates a Manager using stateDir for ephemeral helper assets (such
// as the materialized Pi extension file) and optional history lookup for exact resume.
func NewManager(stateDir string, hist *history.Registry) *Manager {
	if hist == nil {
		hist = history.NewRegistry(nil)
	}
	return &Manager{
		stateDir:   stateDir,
		history:    hist,
		sessions:   make(map[string]Session),
		quotas:     make(map[string]*sidekickv1.QuotaInfo),
		resumeLock: make(map[string]*sync.Mutex),
	}
}

func (m *Manager) lockForResume(key string) *sync.Mutex {
	m.resumeMu.Lock()
	if m.resumeLock == nil {
		m.resumeLock = make(map[string]*sync.Mutex)
	}
	l := m.resumeLock[key]
	if l == nil {
		l = &sync.Mutex{}
		m.resumeLock[key] = l
	}
	m.resumeMu.Unlock()
	return l
}

// RegisterForTest registers a pre-built Session into Manager (used by cross-package tests).
func (m *Manager) RegisterForTest(s Session) {
	if m == nil || s == nil {
		return
	}
	m.mu.Lock()
	m.sessions[s.ID()] = s
	m.mu.Unlock()
}

// WithCommandFactory sets a custom command factory (intended for tests).
func (m *Manager) WithCommandFactory(fn CommandFactory) {
	m.cmdFactory = fn
}

// WithDefaultRuntimeModes configures global and per-tool fallback permission modes.
func (m *Manager) WithDefaultRuntimeModes(defaultMode string, perTool map[string]string) {
	if m == nil {
		return
	}
	m.defaultRuntimeMode = defaultMode
	if len(perTool) > 0 {
		cp := make(map[string]string, len(perTool))
		for k, v := range perTool {
			cp[k] = v
		}
		m.toolRuntimeModes = cp
	} else {
		m.toolRuntimeModes = nil
	}
}

// WithDefaultThinkingLevels configures global and per-tool overrides for the thinking effort a new
// session starts with. Empty values defer to the agent's own config file.
func (m *Manager) WithDefaultThinkingLevels(defaultLevel string, perTool map[string]string) {
	if m == nil {
		return
	}
	m.defaultThinking = defaultLevel
	if len(perTool) > 0 {
		cp := make(map[string]string, len(perTool))
		for k, v := range perTool {
			cp[k] = v
		}
		m.toolThinking = cp
	} else {
		m.toolThinking = nil
	}
}

// AgentDefault is a phone-selected model/thinking pair for a tool.
type AgentDefault struct {
	Model         string
	ThinkingLevel string
}

// WithAgentDefaultProvider sets the source for phone-selected defaults. The provider is called only
// for fresh sessions, after the agent handshake has advertised its models and thinking levels.
func (m *Manager) WithAgentDefaultProvider(fn func(string) AgentDefault) {
	if m != nil {
		m.agentDefault = fn
	}
}

// CanonicalTool normalizes aliases such as "agy" -> "antigravity".
func CanonicalTool(tool string) string {
	t := strings.ToLower(strings.TrimSpace(tool))
	if t == "agy" {
		return "antigravity"
	}
	return t
}

// Supports reports whether tool has a native RPC runtime driver.
func (m *Manager) Supports(tool string) bool {
	if m == nil {
		return false
	}
	switch CanonicalTool(tool) {
	case "pi", "omp", "codex", "claude", "antigravity", "devin", "grok", "opencode":
		return true
	default:
		return false
	}
}

func randomInstanceID() string {
	var b [4]byte
	if _, err := rand.Read(b[:]); err != nil {
		return "00000001"
	}
	return hex.EncodeToString(b[:])
}

func loadAllHistoryMessages(ctx context.Context, p history.Parser, h history.Handle) ([]*sidekickv1.Message, error) {
	if reader, ok := p.(interface {
		AllMessages(context.Context, history.Handle) ([]*sidekickv1.Message, error)
	}); ok {
		return reader.AllMessages(ctx, h)
	}
	// The first page is the tail. Its more flag points *backward*. Reading
	// forward from that tail and reseeding at 1 reuses old phone cursors.
	var out []*sidekickv1.Message
	var before uint64
	for {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		page, more, err := p.Messages(ctx, h, 0, before, 500)
		if err != nil {
			return nil, err
		}
		previous := before
		for i := len(page) - 1; i >= 0; i-- {
			msg := page[i]
			if msg == nil || msg.Seq == 0 || (before != 0 && msg.Seq >= before) {
				continue
			}
			out = append(out, msg)
			before = msg.Seq
		}
		if !more {
			slices.Reverse(out)
			return out, nil
		}
		if previous == before {
			return nil, fmt.Errorf("history pagination made no progress before seq %d", before)
		}
	}
}

// Start launches a new native RPC session for tool in cwd, optionally resuming resumeConvID.
func (m *Manager) Start(ctx context.Context, tool, cwd, resumeConvID, instanceID string) (Session, error) {
	canonical := CanonicalTool(tool)
	if !m.Supports(canonical) {
		return nil, fmt.Errorf("runtime: unsupported tool %q", tool)
	}
	normCwd, err := sid.NormalizeCwd(cwd)
	if err != nil {
		return nil, fmt.Errorf("runtime: normalize cwd: %w", err)
	}
	resumeConvID = strings.TrimSpace(resumeConvID)
	if resumeConvID != "" {
		lk := m.lockForResume(canonical + "\x00" + resumeConvID)
		lk.Lock()
		defer lk.Unlock()
		if existing := m.FindByConversation(canonical, resumeConvID); existing != nil {
			return existing, nil
		}
	}
	if strings.TrimSpace(instanceID) == "" {
		instanceID = randomInstanceID()
	}
	sessionID, err := sid.SID(canonical, normCwd, instanceID)
	if err != nil {
		return nil, fmt.Errorf("runtime: compute sid: %w", err)
	}

	var resumePath string
	var initialMessages []*sidekickv1.Message
	if strings.TrimSpace(resumeConvID) != "" && m.history != nil {
		if h, p, findErr := m.history.Find(ctx, canonical, resumeConvID); findErr == nil {
			resumePath = h.Path
			if normCwd == "" && h.Cwd != "" {
				normCwd = h.Cwd
			}
			if msgs, loadErr := loadAllHistoryMessages(ctx, p, h); loadErr == nil {
				initialMessages = msgs
			}
		}
	}

	spec := StartSpec{
		SID:                sessionID,
		Tool:               canonical,
		Cwd:                normCwd,
		InstanceID:         instanceID,
		ResumeConvID:       resumeConvID,
		ResumePath:         resumePath,
		InitialMessages:    initialMessages,
		StateDir:           m.stateDir,
		DefaultRuntimeMode: resolveLocalDefaultRuntimeMode(canonical, normCwd, m.defaultRuntimeMode, m.toolRuntimeModes, ""),
		// Only an explicit bridge override goes here. The agent's own config file is consulted
		// later, and only when its handshake reported no level — reading it here would shadow
		// the agent's own precedence and leak the developer's home config into every test.
		DefaultThinkingLevel: resolveThinkingOverride(canonical, m.defaultThinking, m.toolThinking),
		CmdFactory:           m.cmdFactory,
	}

	var sess Session
	switch canonical {
	case "pi", "omp":
		sess, err = startPiRPC(ctx, spec)
	case "codex":
		sess, err = startCodexRPC(ctx, spec)
	case "claude":
		sess, err = startClaudeRPC(ctx, spec)
	case "antigravity", "devin", "grok", "opencode":
		sess, err = startACPRPC(ctx, spec)
	}
	if err != nil {
		return nil, err
	}

	applyStartThinkingLevel(ctx, sess, spec)
	// The explicit phone default is the final say for a fresh session. It runs after the
	// bridge/agent fallback chain so a remembered pair wins over both.
	if resumeConvID == "" && m.agentDefault != nil {
		applyAgentDefault(ctx, sess, m.agentDefault(canonical))
	}

	if base := extractSessionBase(sess); base != nil {
		if (canonical == "codex" || canonical == "claude") && resumePath != "" && sess.Config().GetContextUsage() == nil {
			if _, _, u := ReadTranscriptSnapshotByPath(canonical, resumePath); u != nil {
				base.mu.Lock()
				if base.cfg.ContextUsage == nil {
					base.cfg.ContextUsage = u
				}
				base.mu.Unlock()
			}
		}
		base.mu.Lock()
		base.onQuota = m.RecordQuota
		existingQuota := base.cfg.GetQuota()
		base.mu.Unlock()
		if existingQuota != nil {
			m.RecordQuota(canonical, existingQuota)
		}
		base.PersistState()
	}

	m.mu.Lock()
	if prev, ok := m.sessions[sessionID]; ok {
		_ = prev.Close()
	}
	m.sessions[sessionID] = sess
	m.mu.Unlock()
	return sess, nil
}

// Get returns the active runtime session for sessionID, or nil if none.
func (m *Manager) Get(sessionID string) Session {
	if m == nil {
		return nil
	}
	m.mu.RLock()
	defer m.mu.RUnlock()
	return m.sessions[sessionID]
}

// FindByConversation returns a live runtime session matching tool + convID (or sid == convID).
func (m *Manager) FindByConversation(tool, convID string) Session {
	if m == nil || strings.TrimSpace(convID) == "" {
		return nil
	}
	canon := CanonicalTool(tool)
	m.mu.RLock()
	defer m.mu.RUnlock()
	for _, s := range m.sessions {
		if canon != "" && s.Tool() != canon {
			continue
		}
		ps := s.ProtoSession()
		if ps == nil || !ps.Live {
			continue
		}
		if s.ID() == convID {
			return s
		}
		if ps.Conversation != nil && ps.Conversation.Id == convID {
			return s
		}
	}
	return nil
}

// Sessions returns a snapshot slice of all active runtime sessions.
func (m *Manager) Sessions() []Session {
	if m == nil {
		return nil
	}
	m.mu.RLock()
	list := make([]Session, 0, len(m.sessions))
	for _, s := range m.sessions {
		list = append(list, s)
	}
	m.mu.RUnlock()
	return list
}

// List returns proto Session descriptors for all active RPC sessions.
func (m *Manager) List() []*sidekickv1.Session {
	if m == nil {
		return nil
	}
	m.mu.RLock()
	list := make([]Session, 0, len(m.sessions))
	for _, s := range m.sessions {
		list = append(list, s)
	}
	m.mu.RUnlock()

	out := make([]*sidekickv1.Session, 0, len(list))
	for _, s := range list {
		out = append(out, s.ProtoSession())
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].LastActivityUnixMs > out[j].LastActivityUnixMs
	})
	return out
}

// Stop terminates sessionID and removes it from the registry.
func (m *Manager) Stop(_ context.Context, sessionID string) error {
	return m.StopIfCurrent(sessionID, nil)
}

// StopIfCurrent prevents a stale handoff from closing a replacement session.
func (m *Manager) StopIfCurrent(sessionID string, expected Session) error {
	if m == nil {
		return nil
	}
	m.mu.Lock()
	sess, ok := m.sessions[sessionID]
	if expected != nil && sess != expected {
		m.mu.Unlock()
		return fmt.Errorf("session changed during handoff")
	}
	if ok {
		delete(m.sessions, sessionID)
	}
	m.mu.Unlock()
	if !ok {
		return nil
	}
	return sess.Close()
}

// CloseAll terminates every active runtime session.
func (m *Manager) CloseAll() {
	if m == nil {
		return
	}
	m.mu.Lock()
	all := make([]Session, 0, len(m.sessions))
	for id, s := range m.sessions {
		all = append(all, s)
		delete(m.sessions, id)
	}
	m.mu.Unlock()
	for _, s := range all {
		_ = s.Close()
	}
}

// ExecuteBtw runs an isolated out-of-band /btw side question using the manager's CommandFactory if configured.
func (m *Manager) ExecuteBtw(ctx context.Context, req BtwInput) (string, error) {
	if req.CmdFactory == nil && m != nil {
		req.CmdFactory = m.cmdFactory
	}
	return ExecuteBtw(ctx, req)
}

func defaultTitle(tool, cwd string) string {
	base := filepath.Base(cwd)
	if base == "" || base == "." {
		return tool
	}
	return tool + " · " + base
}

func withBoundedTimeout(ctx context.Context, d time.Duration) (context.Context, context.CancelFunc) {
	if ctx == nil {
		return context.WithTimeout(context.Background(), d)
	}
	if dl, ok := ctx.Deadline(); ok && time.Until(dl) <= d {
		return ctx, func() {}
	}
	return context.WithTimeout(ctx, d)
}
