package runtime

import (
	"context"
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

//go:embed pi_extension.ts
var piExtensionSource string

type piPendingResp struct {
	ch chan piRPCEnvelope
}

type piModelRecord struct {
	ID               string             `json:"id"`
	Name             string             `json:"name"`
	Provider         string             `json:"provider"`
	Reasoning        bool               `json:"reasoning"`
	ContextWindow    uint64             `json:"contextWindow"`
	ThinkingLevelMap map[string]*string `json:"thinkingLevelMap"`
	Thinking         *struct {
		Efforts []string `json:"efforts"`
	} `json:"thinking"`
}

type piRPCEnvelope struct {
	ID      string          `json:"id"`
	Type    string          `json:"type"`
	Command string          `json:"command"`
	Success bool            `json:"success"`
	Error   string          `json:"error"`
	Data    json.RawMessage `json:"data"`

	// extension_ui_request fields
	Method      string   `json:"method"`
	Title       string   `json:"title"`
	MessageText string   `json:"message_text"` // internal fallback
	RawMessage  any      `json:"message"`
	NotifyType  string   `json:"notifyType"`
	Options     []string `json:"options"`
	Placeholder string   `json:"placeholder"`
	Prefill     string   `json:"prefill"`

	// message_update / tool_execution fields
	AssistantMessageEvent json.RawMessage `json:"assistantMessageEvent"`
	ToolCallID            string          `json:"toolCallId"`
	ToolName              string          `json:"toolName"`
	Args                  json.RawMessage `json:"args"`
	PartialResult         json.RawMessage `json:"partialResult"`
	Result                json.RawMessage `json:"result"`
	IsError               bool            `json:"isError"`
	Aborted               bool            `json:"aborted"`
}

type piToolMeta struct {
	name   string
	args   string
	done   bool
	failed bool
}

type piRPCSession struct {
	*sessionBase
	proc   *stdioProc
	cancel context.CancelFunc

	rpcMu   sync.Mutex
	pending map[string]*piPendingResp

	modelsMu     sync.Mutex
	models       []piModelRecord
	baseLevels   []string
	activeLevels []string

	// Staged config when changed while agent is actively executing a turn.
	stagedMu       sync.Mutex
	stagedModel    string
	stagedThinking string
	stagedMode     sidekickv1.RuntimeMode

	// Pending interactive extension UI requests waiting for RespondRequest.
	uiMu          sync.Mutex
	uiMethod      map[string]string
	uiTool        map[string]string
	uiMultiSelect map[string]bool

	inAgentTurn atomic.Bool
	slashMu     sync.Mutex
	slashTimer  *time.Timer

	// Live accumulation for active step.
	streamMu      sync.Mutex
	curModel      string
	curThinking   strings.Builder
	curText       strings.Builder
	curStatus     string
	toolCallSeq   map[string]uint64
	toolResultSeq map[string]uint64
	toolMeta      map[string]piToolMeta
	toolLastEmit  map[string]time.Time
}

func materializePiExtension(stateDir string) (string, error) {
	baseDir := stateDir
	if strings.TrimSpace(baseDir) == "" {
		baseDir = os.TempDir()
	}
	dir := filepath.Join(baseDir, "runtime")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return "", err
	}
	target := filepath.Join(dir, "pi-sidekick-rpc.ts")
	if existing, err := os.ReadFile(target); err == nil && string(existing) == piExtensionSource {
		return target, nil
	}
	tmp := fmt.Sprintf("%s.tmp.%d", target, time.Now().UnixNano())
	if err := os.WriteFile(tmp, []byte(piExtensionSource), 0o600); err != nil {
		return "", err
	}
	if err := os.Rename(tmp, target); err != nil {
		_ = os.Remove(tmp)
		return "", err
	}
	return target, nil
}

func mapOmpApprovalMode(mode sidekickv1.RuntimeMode) string {
	switch mode {
	case sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS:
		return "yolo"
	case sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO_ACCEPT_EDITS, sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO:
		return "write"
	default:
		return "always-ask-cached"
	}
}

func startPiRPC(ctx context.Context, spec StartSpec) (*piRPCSession, error) {
	isOMP := CanonicalTool(spec.Tool) == "omp"
	initialMode := spec.DefaultRuntimeMode
	if initialMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		initialMode = sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS
	}

	bin := "pi"
	var args []string
	var extraEnv map[string]string
	if isOMP {
		bin = "omp"
		args = []string{"--mode", "rpc", "--approval-mode", mapOmpApprovalMode(initialMode)}
		if spec.ResumePath != "" {
			args = append(args, "--resume", spec.ResumePath)
		} else if spec.ResumeConvID != "" {
			args = append(args, "--resume", spec.ResumeConvID)
		}
	} else {
		extPath, err := materializePiExtension(spec.StateDir)
		if err != nil {
			return nil, fmt.Errorf("pi materialize extension: %w", err)
		}
		args = []string{"--mode", "rpc", "--extension", extPath}
		if spec.ResumePath != "" {
			args = append(args, "--session", spec.ResumePath)
		} else if spec.ResumeConvID != "" {
			args = append(args, "--session", spec.ResumeConvID)
		}
		extraEnv = map[string]string{
			"SIDEKICK_RUNTIME_MODE": runtimeModeToString(initialMode),
		}
	}

	proc, err := startStdioProc(ctx, spec, bin, args, extraEnv)
	if err != nil {
		return nil, err
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s := &piRPCSession{
		sessionBase:   newSessionBase(spec, initialMode),
		proc:          proc,
		cancel:        cancel,
		pending:       make(map[string]*piPendingResp),
		baseLevels:    defaultThinkingLevels(),
		uiMethod:      make(map[string]string),
		uiTool:        make(map[string]string),
		uiMultiSelect: make(map[string]bool),
		toolCallSeq:   make(map[string]uint64),
		toolResultSeq: make(map[string]uint64),
		toolMeta:      make(map[string]piToolMeta),
		toolLastEmit:  make(map[string]time.Time),
	}
	s.runtimePID = proc.cmd.Process.Pid
	s.cfg.SupportsSteer = true
	s.cfg.SupportsMidTurnConfig = false

	go func() {
		proc.readLines(runCtx, s.handleLine)
		s.cancelIdleSettle()
		s.failPendingRPCs()
		s.markClosed(bin + " rpc exited")
	}()

	// Initial handshake: query active state, available models, and thinking levels.
	initCtx, initCancel := context.WithTimeout(ctx, 10*time.Second)
	defer initCancel()
	_ = s.refreshDiscovery(initCtx)
	return s, nil
}

func (s *piRPCSession) RefreshUsage(ctx context.Context) {
	if ctx == nil {
		ctx = context.Background()
	}
	if !s.inAgentTurn.Load() && len(s.PendingRequests()) == 0 {
		qctx, cancel := context.WithTimeout(ctx, 2*time.Second)
		s.refreshStats(qctx)
		cancel()
	}
	if CanonicalTool(s.tool) == "omp" {
		if q := fetchOmpQuota(ctx, s.cmdFactory, s.cwd, s.Config().GetModel(), 15*time.Second); q != nil {
			s.setQuota(q)
		}
	}
}

func (s *piRPCSession) refreshStatsAsync() {
	qctx, cancel := context.WithTimeout(context.Background(), 2500*time.Millisecond)
	defer cancel()
	s.refreshStats(qctx)
}

func (s *piRPCSession) refreshStats(ctx context.Context) {
	env, err := s.callRPC(ctx, map[string]any{"type": "get_session_stats"})
	if err != nil || !env.Success || len(env.Data) == 0 {
		return
	}
	var st struct {
		Tokens *struct {
			Input      uint64 `json:"input"`
			Output     uint64 `json:"output"`
			CacheRead  uint64 `json:"cacheRead"`
			CacheWrite uint64 `json:"cacheWrite"`
			Total      uint64 `json:"total"`
		} `json:"tokens"`
		Cost         *float64 `json:"cost"`
		ContextUsage *struct {
			Tokens        *uint64  `json:"tokens"`
			ContextWindow uint64   `json:"contextWindow"`
			Percent       *float64 `json:"percent"`
		} `json:"contextUsage"`
	}
	if json.Unmarshal(env.Data, &st) != nil {
		return
	}
	usage := &sidekickv1.ContextUsage{Percent: -1}
	hasAny := false
	if st.Tokens != nil {
		usage.InputTokens = st.Tokens.Input
		usage.OutputTokens = st.Tokens.Output
		usage.CacheReadTokens = st.Tokens.CacheRead
		usage.CacheWriteTokens = st.Tokens.CacheWrite
		if st.Tokens.Total > 0 || st.Tokens.Input > 0 || st.Tokens.Output > 0 {
			hasAny = true
		}
	}
	if st.Cost != nil && *st.Cost > 0 {
		usage.CostUsd = *st.Cost
		usage.HasCost = true
		hasAny = true
	}
	if st.ContextUsage != nil {
		usage.MaxTokens = st.ContextUsage.ContextWindow
		if st.ContextUsage.Tokens != nil {
			usage.UsedTokens = *st.ContextUsage.Tokens
			hasAny = true
		}
		if st.ContextUsage.Percent != nil {
			usage.Percent = roundPercent(*st.ContextUsage.Percent)
			hasAny = true
		} else if usage.MaxTokens > 0 && st.ContextUsage.Tokens != nil {
			usage.Percent = computeContextPercent(usage.UsedTokens, usage.MaxTokens)
			hasAny = true
		}
	}
	if hasAny {
		s.setContextUsage(usage)
	}
}

func (s *piRPCSession) activeModelContextWindow(modelSlug string) uint64 {
	s.modelsMu.Lock()
	defer s.modelsMu.Unlock()
	for _, m := range s.models {
		if m.ContextWindow == 0 {
			continue
		}
		if piModelSlug(m.Provider, m.ID) == modelSlug || m.ID == modelSlug {
			return m.ContextWindow
		}
	}
	return 0
}

func (s *piRPCSession) Close() error {
	s.cancelIdleSettle()
	s.cancel()
	s.cancelPendingUIRequests()
	s.failPendingRPCs()
	err := s.proc.close()
	s.markClosed("session stopped")
	return err
}

func (s *piRPCSession) callRPC(ctx context.Context, cmd map[string]any) (piRPCEnvelope, error) {
	id := s.nextID("pi")
	cmd["id"] = id
	waiter := &piPendingResp{ch: make(chan piRPCEnvelope, 1)}
	s.rpcMu.Lock()
	s.pending[id] = waiter
	s.rpcMu.Unlock()

	if err := s.proc.writeLine(cmd); err != nil {
		s.rpcMu.Lock()
		delete(s.pending, id)
		s.rpcMu.Unlock()
		return piRPCEnvelope{}, err
	}

	select {
	case env, ok := <-waiter.ch:
		if !ok {
			return piRPCEnvelope{}, errors.New("pi rpc connection closed")
		}
		if !env.Success && env.Error != "" {
			return env, errors.New(env.Error)
		}
		return env, nil
	case <-ctx.Done():
		s.rpcMu.Lock()
		delete(s.pending, id)
		s.rpcMu.Unlock()
		return piRPCEnvelope{}, ctx.Err()
	}
}

func (s *piRPCSession) failPendingRPCs() {
	s.rpcMu.Lock()
	for id, w := range s.pending {
		close(w.ch)
		delete(s.pending, id)
	}
	s.rpcMu.Unlock()
}

func (s *piRPCSession) refreshDiscovery(ctx context.Context) error {
	levelsEnv, err := s.callRPC(ctx, map[string]any{"type": "get_available_thinking_levels"})
	if err == nil {
		var ld struct {
			Levels []string `json:"levels"`
		}
		if json.Unmarshal(levelsEnv.Data, &ld) == nil && len(ld.Levels) > 0 {
			s.modelsMu.Lock()
			s.activeLevels = append([]string(nil), ld.Levels...)
			s.modelsMu.Unlock()
		}
	}

	modelsEnv, err := s.callRPC(ctx, map[string]any{"type": "get_available_models"})
	if err == nil {
		var md struct {
			Models []piModelRecord `json:"models"`
		}
		if json.Unmarshal(modelsEnv.Data, &md) == nil {
			s.modelsMu.Lock()
			s.models = md.Models
			s.modelsMu.Unlock()
		}
	}

	stateEnv, err := s.callRPC(ctx, map[string]any{"type": "get_state"})
	if err != nil {
		return err
	}
	s.applyPiStateData(stateEnv.Data)
	return nil
}

func (s *piRPCSession) applyPiStateData(raw json.RawMessage) {
	if len(raw) == 0 {
		return
	}
	var st struct {
		Model         *piModelRecord `json:"model"`
		ThinkingLevel string         `json:"thinkingLevel"`
		IsStreaming   bool           `json:"isStreaming"`
		SessionID     string         `json:"sessionId"`
	}
	if json.Unmarshal(raw, &st) != nil {
		return
	}
	if st.SessionID != "" {
		s.setConversationID(st.SessionID)
	}

	s.modelsMu.Lock()
	modelsCopy := append([]piModelRecord(nil), s.models...)
	baseLevels := append([]string(nil), s.baseLevels...)
	activeLevels := append([]string(nil), s.activeLevels...)
	s.modelsMu.Unlock()

	curSlug := ""
	if st.Model != nil {
		curSlug = piModelSlug(st.Model.Provider, st.Model.ID)
	}

	protoModels := make([]*sidekickv1.ModelOption, 0, len(modelsCopy))
	var activeModelLevels []string
	seen := make(map[string]bool)
	for _, m := range modelsCopy {
		slug := piModelSlug(m.Provider, m.ID)
		if slug == "" || seen[slug] {
			continue
		}
		seen[slug] = true
		isCur := (st.Model != nil && m.ID == st.Model.ID && m.Provider == st.Model.Provider) || slug == curSlug
		lvls := computePiModelLevels(baseLevels, m, isCur, activeLevels)
		if isCur {
			activeModelLevels = lvls
		}
		name := m.Name
		if name == "" {
			name = m.ID
		}
		protoModels = append(protoModels, &sidekickv1.ModelOption{
			Id:             slug,
			Provider:       m.Provider,
			Name:           name,
			Reasoning:      m.Reasoning,
			ThinkingLevels: lvls,
			Current:        isCur,
		})
	}
	if len(activeModelLevels) == 0 && st.Model != nil {
		activeModelLevels = computePiModelLevels(baseLevels, *st.Model, true, activeLevels)
	}

	s.mu.Lock()
	if curSlug != "" {
		s.cfg.Model = curSlug
	}
	if st.ThinkingLevel != "" {
		s.cfg.ThinkingLevel = st.ThinkingLevel
	}
	s.cfg.AvailableModels = protoModels
	s.cfg.AvailableThinkingLevels = activeModelLevels
	if s.cfg.IsRunning != st.IsStreaming {
		// Pi reports the whole status frame, including isStreaming, on every push:
		// only an edge restarts the turn clock.
		now := time.Now().UnixMilli()
		if st.IsStreaming {
			if s.turnStartedMs == 0 {
				s.turnStartedMs = now
			}
		} else {
			s.turnStartedMs = 0
		}
		s.cfg.IsRunning = st.IsStreaming
		s.cfg.TurnStartedUnixMs = s.turnStartedMs
	}
	s.emitConfigLocked()
	s.mu.Unlock()
}

func piModelSlug(provider, id string) string {
	id = strings.TrimSpace(id)
	provider = strings.TrimSpace(provider)
	if id == "" {
		return ""
	}
	if provider == "" || strings.HasPrefix(id, provider+"/") {
		return id
	}
	return provider + "/" + id
}

func computePiModelLevels(base []string, m piModelRecord, isCurrent bool, activeLevels []string) []string {
	if !m.Reasoning {
		return []string{"off"}
	}
	if isCurrent && len(activeLevels) > 0 {
		return append([]string(nil), activeLevels...)
	}
	if m.Thinking != nil && len(m.Thinking.Efforts) > 0 {
		out := []string{"off"}
		seen := map[string]bool{"off": true}
		for _, eff := range m.Thinking.Efforts {
			e := strings.TrimSpace(eff)
			if e == "" || seen[e] {
				continue
			}
			out = append(out, e)
			seen[e] = true
		}
		return out
	}
	out := make([]string, 0, len(base))
	seen := make(map[string]bool)
	for _, l := range base {
		if l == "" || seen[l] {
			continue
		}
		mapped, defined := m.ThinkingLevelMap[l]
		if defined && mapped == nil {
			continue
		}
		if (l == "xhigh" || l == "max") && !defined {
			continue
		}
		out = append(out, l)
		seen[l] = true
	}
	if len(out) == 0 {
		return []string{"off"}
	}
	return out
}

func (s *piRPCSession) resolvePiModel(desired string) (provider, modelID string, ok bool) {
	desired = strings.TrimSpace(desired)
	if desired == "" {
		return "", "", false
	}
	s.modelsMu.Lock()
	defer s.modelsMu.Unlock()
	for _, m := range s.models {
		if piModelSlug(m.Provider, m.ID) == desired || m.ID == desired {
			return m.Provider, m.ID, true
		}
	}
	if idx := strings.IndexByte(desired, '/'); idx > 0 {
		return desired[:idx], desired[idx+1:], true
	}
	return "", desired, true
}

func (s *piRPCSession) SetConfig(ctx context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	if req == nil {
		return s.Config(), nil
	}
	s.mu.Lock()
	running := s.cfg.IsRunning
	curModel := s.cfg.Model
	curThinking := s.cfg.ThinkingLevel
	curMode := s.cfg.RuntimeMode

	nextModel := strings.TrimSpace(req.Model)
	nextThinking := strings.TrimSpace(req.ThinkingLevel)
	nextMode := req.RuntimeMode
	modelChanged := nextModel != "" && nextModel != curModel
	thinkingChanged := nextThinking != "" && nextThinking != curThinking
	modeChanged := nextMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED && nextMode != curMode

	if nextModel != "" {
		s.cfg.Model = nextModel
		for _, opt := range s.cfg.AvailableModels {
			opt.Current = opt.Id == nextModel
			if opt.Current && len(opt.ThinkingLevels) > 0 {
				s.cfg.AvailableThinkingLevels = append([]string(nil), opt.ThinkingLevels...)
			}
		}
		if nextThinking == "" {
			s.cfg.ThinkingLevel = clampThinkingLevel(s.cfg.ThinkingLevel, s.cfg.AvailableThinkingLevels)
		}
	}
	if nextThinking != "" {
		s.cfg.ThinkingLevel = nextThinking
	}
	if nextMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		s.cfg.RuntimeMode = nextMode
	}
	clampedThinking := s.cfg.ThinkingLevel
	s.emitConfigLocked()
	s.mu.Unlock()

	// Thinking level applies immediately even mid-turn: Pi acknowledges
	// set_thinking_level while isStreaming is true (verified against the real CLI), and waiting for
	// the next SendPrompt left the slider showing a value the agent had never received.
	// Model and mode changes are still staged, because swapping the model mid-answer would
	// interrupt the turn in progress.
	if thinkingChanged && nextThinking != "" {
		if err := s.applyConfigLive(ctx, false, "", true, nextThinking, false, sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED); err != nil {
			// Roll the optimistic value back so the UI does not keep showing a level the agent rejected.
			s.mu.Lock()
			s.cfg.ThinkingLevel = curThinking
			s.emitConfigLocked()
			s.mu.Unlock()
			return s.Config(), err
		}
	}
	if running {
		// Stage model/thinking for the next SendPrompt without interrupting an active turn.
		s.stagedMu.Lock()
		if modelChanged {
			s.stagedModel = nextModel
		}
		if modelChanged && !thinkingChanged {
			// A model swap re-clamps the effort against the new model's levels, so carry that along.
			s.stagedThinking = clampedThinking
		}
		if modeChanged {
			s.stagedMode = nextMode
		}
		s.stagedMu.Unlock()
		return s.Config(), nil
	}

	if err := s.applyConfigLive(ctx, modelChanged, nextModel, thinkingChanged || modelChanged, chooseNonEmpty(nextThinking, clampedThinking), modeChanged, nextMode); err != nil {
		return s.Config(), err
	}
	return s.Config(), nil
}

func chooseNonEmpty(a, b string) string {
	if strings.TrimSpace(a) != "" {
		return a
	}
	return b
}

func (s *piRPCSession) applyConfigLive(ctx context.Context, applyModel bool, model string, applyThinking bool, thinking string, applyMode bool, mode sidekickv1.RuntimeMode) error {
	cctx, cancel := withBoundedTimeout(ctx, 10*time.Second)
	defer cancel()
	if applyModel && model != "" {
		if prov, mid, ok := s.resolvePiModel(model); ok && prov != "" && mid != "" {
			if _, err := s.callRPC(cctx, map[string]any{
				"type":     "set_model",
				"provider": prov,
				"modelId":  mid,
			}); err != nil {
				return err
			}
		}
		if levelsEnv, err := s.callRPC(cctx, map[string]any{"type": "get_available_thinking_levels"}); err == nil {
			var ld struct {
				Levels []string `json:"levels"`
			}
			if json.Unmarshal(levelsEnv.Data, &ld) == nil && len(ld.Levels) > 0 {
				s.modelsMu.Lock()
				s.activeLevels = append([]string(nil), ld.Levels...)
				s.modelsMu.Unlock()
				if thinking != "" {
					thinking = clampThinkingLevel(thinking, ld.Levels)
				}
			}
		}
	}
	if applyThinking && thinking != "" {
		if _, err := s.callRPC(cctx, map[string]any{
			"type":  "set_thinking_level",
			"level": thinking,
		}); err != nil {
			return err
		}
	}
	if applyModel && model != "" {
		if stateEnv, err := s.callRPC(cctx, map[string]any{"type": "get_state"}); err == nil {
			s.applyPiStateData(stateEnv.Data)
		}
	}
	if applyMode && mode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED && CanonicalTool(s.tool) != "omp" {
		// Ignore response errors if custom command isn't active in tests.
		_ = s.proc.writeLine(map[string]any{
			"type":              "prompt",
			"message":           "/sidekick-mode " + runtimeModeToString(mode),
			"streamingBehavior": "steer",
		})
	}
	return nil
}

func (s *piRPCSession) cancelIdleSettle() {
	s.slashMu.Lock()
	if s.slashTimer != nil {
		s.slashTimer.Stop()
		s.slashTimer = nil
	}
	s.slashMu.Unlock()
}

func (s *piRPCSession) scheduleIdleSettle(delay time.Duration) {
	s.slashMu.Lock()
	if s.slashTimer != nil {
		s.slashTimer.Stop()
	}
	var t *time.Timer
	t = time.AfterFunc(delay, func() {
		s.slashMu.Lock()
		active := s.slashTimer == t
		if active {
			s.slashTimer = nil
		}
		s.slashMu.Unlock()
		if !active || s.inAgentTurn.Load() || s.hasOpenRequests() {
			return
		}
		s.settleIdleTurn()
	})
	s.slashTimer = t
	s.slashMu.Unlock()
}

func (s *piRPCSession) settleIdleTurn() {
	s.streamMu.Lock()
	s.curThinking.Reset()
	s.curText.Reset()
	s.curStatus = ""
	m := s.curModel
	s.streamMu.Unlock()
	s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: m})
	s.flushDraftNow()
	s.setRunning(false)
}

func (s *piRPCSession) SendPrompt(ctx context.Context, text string) error {
	s.stopping.Store(false)
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return nil
	}

	s.stagedMu.Lock()
	sm, st, smode := s.stagedModel, s.stagedThinking, s.stagedMode
	s.stagedModel, s.stagedThinking, s.stagedMode = "", "", sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED
	s.stagedMu.Unlock()

	if sm != "" || st != "" || smode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		_ = s.applyConfigLive(ctx, sm != "", sm, st != "" || sm != "", st, smode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, smode)
	}

	model := ""
	if cfg := s.Config(); cfg != nil {
		model = cfg.Model
	}

	if q, ok := isBtwCommand(trimmed); ok {
		if CanonicalTool(s.tool) == "omp" {
			s.handleOutOfBandBtw(trimmed, q)
			return nil
		}
		s.cancelIdleSettle()
		s.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
		})
		s.setRunning(true)
		s.updateDraft(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  model,
			Status: "旁白思考中…",
		})
		msg := "/sidekick-btw"
		if q != "" {
			msg = "/sidekick-btw " + q
		}
		return s.proc.writeLine(map[string]any{
			"type":              "prompt",
			"message":           msg,
			"streamingBehavior": "steer",
		})
	}

	if trimmed == "/compact" || strings.HasPrefix(trimmed, "/compact ") {
		return s.Compact(ctx, strings.TrimSpace(strings.TrimPrefix(trimmed, "/compact")))
	}
	if s.isClosed() || !s.proc.alive() {
		return errors.New("agent session process has exited")
	}

	s.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
	})
	if s.inAgentTurn.Load() {
		s.streamMu.Lock()
		s.curStatus = "已插队引导…"
		draft := &sidekickv1.StreamingDraft{
			Active:   true,
			Thinking: strings.TrimSpace(s.curThinking.String()),
			Text:     s.curText.String(),
			Status:   s.curStatus,
			Model:    chooseNonEmpty(s.curModel, model),
		}
		s.streamMu.Unlock()
		s.updateDraft(draft)
		s.flushDraftNow()
	} else {
		s.setRunning(true)
		s.updateDraft(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  model,
			Status: "思考中…",
		})
	}
	if err := s.proc.writeLine(map[string]any{
		"type":              "prompt",
		"message":           trimmed,
		"streamingBehavior": "steer",
	}); err != nil {
		return err
	}
	if strings.HasPrefix(trimmed, "/") && !s.inAgentTurn.Load() {
		// Non-LLM Pi extension commands do not emit agent_start/agent_end; settle automatically if idle.
		s.scheduleIdleSettle(1500 * time.Millisecond)
	}
	return nil
}

func (s *piRPCSession) Compact(_ context.Context, instructions string) error {
	s.cancelIdleSettle()
	model := s.Config().GetModel()
	trimmed := strings.TrimSpace(instructions)
	if _, _, err := s.beginCompact(model, trimmed); err != nil {
		return err
	}
	cmd := map[string]any{"type": "compact"}
	if trimmed != "" {
		cmd["customInstructions"] = trimmed
	}
	if err := s.proc.writeLine(cmd); err != nil {
		s.finishCompact(model, err.Error(), 0)
		return err
	}
	return nil
}

func (s *piRPCSession) cancelPendingUIRequests() {
	s.uiMu.Lock()
	if len(s.uiMethod) == 0 {
		s.uiMu.Unlock()
		return
	}
	ids := make([]string, 0, len(s.uiMethod))
	for id := range s.uiMethod {
		ids = append(ids, id)
		delete(s.uiMethod, id)
		delete(s.uiTool, id)
		delete(s.uiMultiSelect, id)
	}
	s.uiMu.Unlock()

	for _, reqID := range ids {
		s.resolveRequest(reqID)
		_ = s.proc.writeLine(map[string]any{
			"type":      "extension_ui_response",
			"id":        reqID,
			"cancelled": true,
		})
	}
}

func (s *piRPCSession) updateDraft(draft *sidekickv1.StreamingDraft) {
	s.updateDraftCoalesced(draft)
}

func (s *piRPCSession) Interrupt(_ context.Context) error {
	s.cancelIdleSettle()
	s.cancelPendingUIRequests()
	if s.Config().GetIsRunning() {
		s.streamMu.Lock()
		s.curStatus = "正在停止…"
		thinking := strings.TrimSpace(s.curThinking.String())
		text := s.curText.String()
		model := chooseNonEmpty(s.curModel, s.Config().GetModel())
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active:   true,
			Thinking: thinking,
			Text:     text,
			Status:   "正在停止…",
			Model:    model,
		})
		s.flushDraftNow()
	}
	_ = s.proc.writeLine(map[string]any{"type": "clear_queue"})
	s.stopping.Store(true)
	err := s.proc.writeLine(map[string]any{"type": "abort"})
	if err != nil {
		s.stopping.Store(false)
		return err
	}
	// Pi's RPC abort waits for agent_settled before acknowledging. The phone
	// should reflect the successful stop immediately, not wait for that event.
	s.inAgentTurn.Store(false)
	s.settleIdleTurn()
	return nil
}

func (s *piRPCSession) RespondRequest(_ context.Context, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.RequestId) == "" {
		return errors.New("missing request_id")
	}
	s.uiMu.Lock()
	method := s.uiMethod[req.RequestId]
	toolName := s.uiTool[req.RequestId]
	isMulti := s.uiMultiSelect[req.RequestId]
	delete(s.uiMethod, req.RequestId)
	delete(s.uiTool, req.RequestId)
	delete(s.uiMultiSelect, req.RequestId)
	s.uiMu.Unlock()

	if req.Cancelled {
		s.resolveRequest(req.RequestId)
		err := s.proc.writeLine(map[string]any{
			"type":      "extension_ui_response",
			"id":        req.RequestId,
			"cancelled": true,
		})
		if !s.inAgentTurn.Load() {
			s.scheduleIdleSettle(800 * time.Millisecond)
		}
		return err
	}

	switch method {
	case "confirm":
		dec := strings.ToLower(strings.TrimSpace(req.Decision))
		confirmed := dec == "accept" || dec == "acceptforsession" || dec == "allow" || dec == "yes"
		if dec == "acceptforsession" && toolName != "" {
			s.markToolApprovedForSession(toolName)
		}
		s.resolveRequest(req.RequestId)
		err := s.proc.writeLine(map[string]any{
			"type":      "extension_ui_response",
			"id":        req.RequestId,
			"confirmed": confirmed,
		})
		if !s.inAgentTurn.Load() {
			s.scheduleIdleSettle(800 * time.Millisecond)
		}
		return err
	default:
		var val string
		if isMulti && len(req.Answers) > 0 {
			a := req.Answers[0]
			sel := strings.Join(a.SelectedValues, ",")
			custom := strings.TrimSpace(a.CustomText)
			if custom == "" {
				custom = strings.TrimSpace(req.Feedback)
			}
			switch {
			case sel != "" && custom != "":
				val = sel + "; " + custom
			case sel != "":
				val = sel
			case custom != "":
				val = "; " + custom
			}
		} else {
			val = strings.TrimSpace(req.Feedback)
			if val == "" && len(req.Answers) > 0 {
				a := req.Answers[0]
				if strings.TrimSpace(a.CustomText) != "" {
					val = strings.TrimSpace(a.CustomText)
				} else if len(a.SelectedValues) > 0 {
					val = strings.Join(a.SelectedValues, ", ")
				}
			}
		}
		s.resolveRequest(req.RequestId)
		err := s.proc.writeLine(map[string]any{
			"type":  "extension_ui_response",
			"id":    req.RequestId,
			"value": val,
		})
		if !s.inAgentTurn.Load() {
			s.scheduleIdleSettle(800 * time.Millisecond)
		}
		return err
	}
}

func (s *piRPCSession) handleLine(raw []byte) {
	var env piRPCEnvelope
	if json.Unmarshal(raw, &env) != nil {
		return
	}

	if env.Type == "response" {
		if env.ID != "" {
			s.rpcMu.Lock()
			w, ok := s.pending[env.ID]
			if ok {
				delete(s.pending, env.ID)
			}
			s.rpcMu.Unlock()
			if ok {
				w.ch <- env
			}
			return
		}
		if env.Command == "compact" {
			s.cancelIdleSettle()
			model := s.Config().GetModel()
			if !env.Success && env.Error != "" {
				s.finishCompact(model, env.Error, 0)
				return
			}
			var compactRes struct {
				TokensBefore uint64 `json:"tokensBefore"`
			}
			if len(env.Data) > 0 && json.Unmarshal(env.Data, &compactRes) == nil && compactRes.TokensBefore > 0 {
				s.setCompactBeforeTokens(compactRes.TokensBefore)
			}
			go func() {
				qctx, cancel := context.WithTimeout(context.Background(), 1200*time.Millisecond)
				s.refreshStats(qctx)
				cancel()
				s.finishCompact(s.Config().GetModel(), "", s.Config().GetContextUsage().GetUsedTokens())
			}()
			return
		}
		if !env.Success && env.Error != "" {
			s.cancelIdleSettle()
			if !s.inAgentTurn.Load() {
				s.settleIdleTurn()
			}
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[Pi 错误] " + env.Error}},
			})
			return
		}
		return
	}

	switch env.Type {
	case "agent_start":
		if s.stopping.Load() {
			s.stopping.Store(false)
			return
		}
		s.inAgentTurn.Store(true)
		s.cancelIdleSettle()
		s.setRunning(true)
		s.streamMu.Lock()
		s.curThinking.Reset()
		s.curText.Reset()
		s.curStatus = "思考中…"
		if cfg := s.Config(); cfg != nil && cfg.Model != "" {
			s.curModel = cfg.Model
		}
		m := s.curModel
		s.streamMu.Unlock()
		s.updateDraft(&sidekickv1.StreamingDraft{Active: true, Model: m, Status: "思考中…"})

	case "message_start":
		var rawMsg struct {
			Message struct {
				Role  string `json:"role"`
				Model string `json:"model"`
			} `json:"message"`
		}
		if json.Unmarshal(raw, &rawMsg) == nil && rawMsg.Message.Role == "assistant" {
			s.streamMu.Lock()
			s.curThinking.Reset()
			s.curText.Reset()
			if rawMsg.Message.Model != "" {
				s.curModel = rawMsg.Message.Model
			}
			s.curStatus = "思考中…"
			s.streamMu.Unlock()
		}

	case "message_update":
		s.handleMessageUpdate(env.AssistantMessageEvent)

	case "message_end":
		s.handleMessageEnd(raw)

	case "tool_execution_start":
		toolName := chooseNonEmpty(env.ToolName, "工具")
		argsStr := strings.TrimSpace(string(env.Args))
		if env.ToolCallID != "" {
			s.upsertPiToolCall(env.ToolCallID, toolName, argsStr, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
		}
		s.streamMu.Lock()
		s.curStatus = "正在运行 " + toolName + "…"
		draft := &sidekickv1.StreamingDraft{
			Active:   true,
			Thinking: strings.TrimSpace(s.curThinking.String()),
			Text:     s.curText.String(),
			Status:   s.curStatus,
			Model:    chooseNonEmpty(s.curModel, s.Config().GetModel()),
		}
		s.streamMu.Unlock()
		s.updateDraft(draft)

	case "tool_execution_update":
		if env.ToolCallID != "" {
			partialOut := extractPiToolResultText(env.PartialResult)
			if partialOut != "" {
				s.streamMu.Lock()
				last := s.toolLastEmit[env.ToolCallID]
				shouldEmit := time.Since(last) >= 100*time.Millisecond
				if shouldEmit {
					s.toolLastEmit[env.ToolCallID] = time.Now()
				}
				s.streamMu.Unlock()
				if shouldEmit {
					s.upsertPiToolResult(env.ToolCallID, partialOut, false)
				}
			}
		}

	case "tool_execution_end":
		outStr := extractPiToolResultText(env.Result)
		if env.ToolCallID != "" {
			s.streamMu.Lock()
			meta := s.toolMeta[env.ToolCallID]
			meta.done = true
			meta.failed = env.IsError
			if env.ToolName != "" {
				meta.name = env.ToolName
			}
			s.toolMeta[env.ToolCallID] = meta
			delete(s.toolLastEmit, env.ToolCallID)
			s.curStatus = "思考中…"
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    chooseNonEmpty(s.curModel, s.currentModel()),
			}
			s.streamMu.Unlock()

			st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			if env.IsError {
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
			}
			s.upsertPiToolCall(env.ToolCallID, env.ToolName, "", st)
			s.upsertPiToolResult(env.ToolCallID, outStr, env.IsError)
			s.updateDraft(draft)
		}

	case "extension_ui_request":
		s.handleExtensionUIRequest(env)

	case "agent_settled", "agent_end":
		s.stopping.Store(false)
		s.inAgentTurn.Store(false)
		s.cancelIdleSettle()
		s.settleIdleTurn()
		go s.refreshStatsAsync()
	}
}

func (s *piRPCSession) upsertPiToolCall(callID, name, inputJSON string, status sidekickv1.ToolCallStatus) {
	if callID == "" {
		return
	}
	s.streamMu.Lock()
	seq := s.toolCallSeq[callID]
	meta := s.toolMeta[callID]
	if strings.TrimSpace(name) != "" {
		meta.name = strings.TrimSpace(name)
	}
	if strings.TrimSpace(inputJSON) != "" && strings.TrimSpace(inputJSON) != "null" {
		meta.args = strings.TrimSpace(inputJSON)
	}
	effName := chooseNonEmpty(meta.name, "tool")
	effArgs := chooseNonEmpty(meta.args, "{}")
	s.toolMeta[callID] = meta
	model := chooseNonEmpty(s.curModel, s.Config().GetModel())
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolCall{
			ToolCall: &sidekickv1.ToolCallPart{
				CallId:    callID,
				Name:      effName,
				InputJson: effArgs,
				Status:    status,
			},
		},
	}
	if seq > 0 {
		if msg := s.updateMessage(seq, sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part); msg != nil && msg.Seq != seq {
			// Stale call id from an earlier turn: the update was appended instead of
			// overwriting history, so re-point the map at the new message.
			s.streamMu.Lock()
			s.toolCallSeq[callID] = msg.Seq
			s.streamMu.Unlock()
		}
		return
	}
	if msg := s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part); msg != nil {
		s.streamMu.Lock()
		s.toolCallSeq[callID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *piRPCSession) upsertPiToolResult(callID, output string, isError bool) {
	if callID == "" {
		return
	}
	outStr := tailString(output, 16*1024)
	s.streamMu.Lock()
	seq := s.toolResultSeq[callID]
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolResult{
			ToolResult: &sidekickv1.ToolResultPart{
				CallId:  callID,
				Output:  outStr,
				IsError: isError,
			},
		},
	}
	if seq > 0 {
		if msg := s.updateMessage(seq, sidekickv1.Role_ROLE_TOOL, callID+"-res", "", part); msg != nil && msg.Seq != seq {
			s.streamMu.Lock()
			s.toolResultSeq[callID] = msg.Seq
			s.streamMu.Unlock()
		}
		return
	}
	if msg := s.appendMessage(sidekickv1.Role_ROLE_TOOL, callID+"-res", "", part); msg != nil {
		s.streamMu.Lock()
		s.toolResultSeq[callID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *piRPCSession) handleMessageUpdate(raw json.RawMessage) {
	if len(raw) == 0 {
		return
	}
	var ame struct {
		Type     string `json:"type"`
		ID       string `json:"id"`
		Delta    string `json:"delta"`
		ToolName string `json:"toolName"`
		ToolCall *struct {
			ID        string          `json:"id"`
			Name      string          `json:"name"`
			Arguments json.RawMessage `json:"arguments"`
		} `json:"toolCall"`
	}
	if json.Unmarshal(raw, &ame) != nil {
		return
	}
	var pendingCallID, pendingToolName, pendingArgs string
	var pendingStatus sidekickv1.ToolCallStatus

	s.streamMu.Lock()
	switch ame.Type {
	case "thinking_start":
		if s.curStatus == "" {
			s.curStatus = "思考中…"
		}
	case "thinking_delta":
		s.curThinking.WriteString(ame.Delta)
		s.curStatus = "思考中…"
	case "text_start":
		s.curStatus = "正在生成回复…"
	case "text_delta":
		s.curText.WriteString(ame.Delta)
		s.curStatus = "正在生成回复…"
	case "toolcall_start":
		if ame.ToolName != "" {
			s.curStatus = "准备调用 " + ame.ToolName + "…"
		}
		if ame.ID != "" {
			pendingCallID = ame.ID
			pendingToolName = ame.ToolName
			pendingArgs = "{}"
			pendingStatus = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING
		}
	case "toolcall_end":
		if ame.ToolCall != nil && ame.ToolCall.ID != "" {
			pendingCallID = ame.ToolCall.ID
			pendingToolName = ame.ToolCall.Name
			pendingArgs = strings.TrimSpace(string(ame.ToolCall.Arguments))
			pendingStatus = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
		}
	default:
		s.streamMu.Unlock()
		return
	}
	draft := &sidekickv1.StreamingDraft{
		Active:   true,
		Thinking: strings.TrimSpace(s.curThinking.String()),
		Text:     s.curText.String(),
		Status:   s.curStatus,
		Model:    chooseNonEmpty(s.curModel, s.currentModel()),
	}
	s.streamMu.Unlock()

	if pendingCallID != "" {
		s.upsertPiToolCall(pendingCallID, pendingToolName, pendingArgs, pendingStatus)
	}
	s.updateDraft(draft)
}

func (s *piRPCSession) handleMessageEnd(raw []byte) {
	var msgEnv struct {
		Message struct {
			ID           string          `json:"id"`
			Role         string          `json:"role"`
			Model        string          `json:"model"`
			StopReason   string          `json:"stopReason"`
			ErrorMessage string          `json:"errorMessage"`
			Content      json.RawMessage `json:"content"`
			Usage        *struct {
				Input       uint64 `json:"input"`
				Output      uint64 `json:"output"`
				CacheRead   uint64 `json:"cacheRead"`
				CacheWrite  uint64 `json:"cacheWrite"`
				TotalTokens uint64 `json:"totalTokens"`
				Cost        *struct {
					Total float64 `json:"total"`
				} `json:"cost"`
			} `json:"usage"`
		} `json:"message"`
	}
	if json.Unmarshal(raw, &msgEnv) != nil || msgEnv.Message.Role != "assistant" {
		return
	}
	parts := parsePiContentParts(msgEnv.Message.Content)
	model := chooseNonEmpty(msgEnv.Message.Model, s.Config().GetModel())
	if u := msgEnv.Message.Usage; u != nil {
		used := u.TotalTokens
		if used == 0 {
			used = u.Input + u.CacheRead + u.CacheWrite + u.Output
		}
		if used > 0 {
			maxWin := s.activeModelContextWindow(model)
			if maxWin == 0 {
				if prev := s.Config().GetContextUsage(); prev != nil {
					maxWin = prev.GetMaxTokens()
				}
			}
			cu := &sidekickv1.ContextUsage{
				UsedTokens:       used,
				MaxTokens:        maxWin,
				Percent:          computeContextPercent(used, maxWin),
				InputTokens:      u.Input,
				OutputTokens:     u.Output,
				CacheReadTokens:  u.CacheRead,
				CacheWriteTokens: u.CacheWrite,
			}
			if prev := s.Config().GetContextUsage(); prev != nil {
				cu.InputTokens += prev.GetInputTokens()
				cu.OutputTokens += prev.GetOutputTokens()
				cu.CacheReadTokens += prev.GetCacheReadTokens()
				cu.CacheWriteTokens += prev.GetCacheWriteTokens()
				if prev.GetHasCost() {
					cu.CostUsd = prev.GetCostUsd()
					cu.HasCost = true
				}
			}
			if u.Cost != nil && u.Cost.Total > 0 {
				cu.CostUsd += u.Cost.Total
				cu.HasCost = true
			}
			s.setContextUsage(cu)
		}
	}

	var nonToolParts []*sidekickv1.Part
	var toolParts []*sidekickv1.ToolCallPart
	for _, p := range parts {
		if tc := p.GetToolCall(); tc != nil {
			toolParts = append(toolParts, tc)
		} else {
			nonToolParts = append(nonToolParts, p)
		}
	}

	if len(nonToolParts) == 0 && len(toolParts) == 0 {
		errTxt := strings.TrimSpace(msgEnv.Message.ErrorMessage)
		if errTxt == "" {
			return
		}
		nonToolParts = append(nonToolParts, &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "⚠️ " + errTxt}},
		})
	}

	if len(nonToolParts) > 0 {
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, msgEnv.Message.ID, model, nonToolParts...)
	}

	hasNonQuestionTool := false
	for _, tc := range toolParts {
		n := strings.ToLower(strings.TrimSpace(tc.Name))
		if n != "ask_user_question" && n != "askuserquestion" && n != "ask_question" {
			hasNonQuestionTool = true
		}
		s.streamMu.Lock()
		meta := s.toolMeta[tc.CallId]
		s.streamMu.Unlock()
		st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
		if meta.done {
			if meta.failed {
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
			} else {
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			}
		}
		s.upsertPiToolCall(tc.CallId, tc.Name, tc.InputJson, st)
	}

	s.streamMu.Lock()
	s.curThinking.Reset()
	s.curText.Reset()
	curStatus := s.curStatus
	s.streamMu.Unlock()

	keepActive := hasNonQuestionTool || len(toolParts) > 0 || msgEnv.Message.StopReason == "toolUse"
	if keepActive {
		s.updateDraft(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  model,
			Status: curStatus,
		})
	} else {
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active: false,
			Model:  model,
		})
	}
}

func parsePiContentParts(raw json.RawMessage) []*sidekickv1.Part {
	if len(raw) == 0 {
		return nil
	}
	var str string
	if json.Unmarshal(raw, &str) == nil && strings.TrimSpace(str) != "" {
		return []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: str}}}}
	}
	var blocks []struct {
		Type      string          `json:"type"`
		Text      string          `json:"text"`
		Thinking  string          `json:"thinking"`
		ID        string          `json:"id"`
		Name      string          `json:"name"`
		Arguments json.RawMessage `json:"arguments"`
	}
	if json.Unmarshal(raw, &blocks) != nil {
		return nil
	}
	var out []*sidekickv1.Part
	for _, b := range blocks {
		switch b.Type {
		case "thinking":
			if strings.TrimSpace(b.Thinking) != "" {
				out = append(out, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: b.Thinking}}})
			}
		case "text":
			if strings.TrimSpace(b.Text) != "" {
				out = append(out, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: b.Text}}})
			}
		case "toolCall":
			argsStr := strings.TrimSpace(string(b.Arguments))
			if argsStr == "" {
				argsStr = "{}"
			}
			out = append(out, &sidekickv1.Part{Kind: &sidekickv1.Part_ToolCall{
				ToolCall: &sidekickv1.ToolCallPart{
					CallId:    b.ID,
					Name:      b.Name,
					InputJson: argsStr,
					Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
				},
			}})
		}
	}
	return out
}

func extractPiToolResultText(raw json.RawMessage) string {
	if len(raw) == 0 {
		return ""
	}
	var str string
	if json.Unmarshal(raw, &str) == nil {
		return str
	}
	var obj struct {
		Content json.RawMessage `json:"content"`
	}
	if json.Unmarshal(raw, &obj) == nil && len(obj.Content) > 0 {
		if json.Unmarshal(obj.Content, &str) == nil {
			return str
		}
		var blocks []struct {
			Text string `json:"text"`
		}
		if json.Unmarshal(obj.Content, &blocks) == nil {
			var parts []string
			for _, b := range blocks {
				if b.Text != "" {
					parts = append(parts, b.Text)
				}
			}
			if len(parts) > 0 {
				return strings.Join(parts, "\n")
			}
		}
	}
	return strings.TrimSpace(string(raw))
}

var (
	rePiNumberedOption = regexp.MustCompile(`^(\d+)\.\s+(.+)$`)
	rePiPreviewHeader  = regexp.MustCompile(`^---\s+(?:(\d+)\.\s+)?(.+?)\s+preview\s+---$`)
)

func (s *piRPCSession) handleExtensionUIRequest(env piRPCEnvelope) {
	msgText, _ := env.RawMessage.(string)
	switch env.Method {
	case "notify":
		s.handlePiNotify(msgText, env.NotifyType)
		return
	case "setStatus", "setWidget", "setTitle", "set_editor_text":
		return
	}

	if env.Method == "confirm" {
		s.cancelIdleSettle()
		toolName := extractToolFromConfirmTitle(env.Title)
		if toolName != "" && s.isToolApprovedForSession(toolName) {
			_ = s.proc.writeLine(map[string]any{
				"type":      "extension_ui_response",
				"id":        env.ID,
				"confirmed": true,
			})
			return
		}
		s.uiMu.Lock()
		s.uiMethod[env.ID] = "confirm"
		s.uiTool[env.ID] = toolName
		s.uiMultiSelect[env.ID] = false
		s.uiMu.Unlock()

		s.openRequest(&sidekickv1.RuntimeRequest{
			RequestId: env.ID,
			Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
			Title:     chooseNonEmpty(env.Title, "允许执行工具？"),
			Detail:    msgText,
			ToolName:  toolName,
			ApprovalOptions: []*sidekickv1.RuntimeRequestOption{
				{Id: "accept", Label: "允许一次"},
				{Id: "acceptForSession", Label: "本会话允许"},
				{Id: "decline", Label: "拒绝"},
			},
			Dismissible: true,
		})
		return
	}

	isKnownInput := env.Method == "select" || env.Method == "input" || env.Method == "editor"
	if !isKnownInput {
		// Unrenderable third-party custom UI dialog: degrade into selectable/input question when possible,
		// or auto-cancel immediately so extension awaits never deadlock in RPC mode.
		if env.ID == "" {
			return
		}
		if len(env.Options) == 0 && strings.TrimSpace(env.Title) == "" && strings.TrimSpace(msgText) == "" {
			_ = s.proc.writeLine(map[string]any{
				"type":      "extension_ui_response",
				"id":        env.ID,
				"cancelled": true,
			})
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{
					Text: fmt.Sprintf("[Pi 提示] 扩展请求了暂不支持的远程弹窗 (%s)，已自动取消以避免阻塞。", chooseNonEmpty(env.Method, "custom")),
				}},
			})
			return
		}
	}

	s.cancelIdleSettle()
	var (
		question *sidekickv1.RuntimeQuestion
		reqTitle string
		isMulti  bool
	)
	if env.Method == "select" || (len(env.Options) > 0 && env.Method != "input" && env.Method != "editor") {
		question, reqTitle = parsePiSelectQuestion(env.ID, env.Title, msgText, env.Options)
	} else {
		question, reqTitle, isMulti = parsePiInputQuestion(env.ID, env.Title, msgText, env.Prefill, env.Placeholder)
	}

	s.uiMu.Lock()
	s.uiMethod[env.ID] = env.Method
	s.uiMultiSelect[env.ID] = isMulti
	s.uiMu.Unlock()

	s.openRequest(&sidekickv1.RuntimeRequest{
		RequestId:   env.ID,
		Kind:        sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT,
		Title:       reqTitle,
		Dismissible: true,
		Questions:   []*sidekickv1.RuntimeQuestion{question},
	})
}

func (s *piRPCSession) handlePiNotify(rawMsg, notifyType string) {
	text := strings.TrimSpace(rawMsg)
	if text == "" {
		return
	}
	if strings.HasPrefix(text, "__sidekick_btw__:") {
		s.cancelIdleSettle()
		payload := strings.TrimPrefix(text, "__sidekick_btw__:")
		var parsed struct {
			Question string `json:"question"`
			Answer   string `json:"answer"`
		}
		formatted := payload
		if json.Unmarshal([]byte(payload), &parsed) == nil && strings.TrimSpace(parsed.Answer) != "" {
			if strings.TrimSpace(parsed.Question) != "" {
				formatted = fmt.Sprintf("> **[旁白 /btw]** %s\n\n%s", strings.TrimSpace(parsed.Question), strings.TrimSpace(parsed.Answer))
			} else {
				formatted = fmt.Sprintf("**[旁白 /btw]**\n\n%s", strings.TrimSpace(parsed.Answer))
			}
		}
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: formatted}},
		})
		if !s.inAgentTurn.Load() {
			s.settleIdleTurn()
		}
		return
	}
	if strings.HasPrefix(text, "__sidekick_btw_err__:") {
		s.cancelIdleSettle()
		errMsg := strings.TrimSpace(strings.TrimPrefix(text, "__sidekick_btw_err__:"))
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[旁白 /btw] " + errMsg}},
		})
		if !s.inAgentTurn.Load() {
			s.settleIdleTurn()
		}
		return
	}
	switch strings.ToLower(strings.TrimSpace(notifyType)) {
	case "error":
		s.cancelIdleSettle()
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[Pi 错误] " + text}},
		})
		if !s.inAgentTurn.Load() {
			s.settleIdleTurn()
		}
	case "warning":
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[Pi 提示] " + text}},
		})
	default:
		if !s.inAgentTurn.Load() {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[Pi] " + text}},
			})
		}
	}
}

func splitPiHeaderAndBody(rawTitle, fallbackMsg string) (header, body string) {
	body = strings.TrimSpace(chooseNonEmpty(rawTitle, fallbackMsg))
	if strings.HasPrefix(body, "[") {
		if end := strings.IndexByte(body, ']'); end > 1 && end < 48 {
			h := strings.TrimSpace(body[1:end])
			rest := strings.TrimSpace(body[end+1:])
			if h != "" && rest != "" {
				return h, rest
			}
		}
	}
	return "", body
}

func extractPiPreviews(body string) (string, map[string]string, map[string]string) {
	byNum := make(map[string]string)
	byLabel := make(map[string]string)
	lines := strings.Split(body, "\n")
	var mainLines []string
	var curNum, curLabel string
	var curPreview []string
	flushPreview := func() {
		if curLabel == "" && curNum == "" {
			return
		}
		txt := strings.TrimSpace(strings.Join(curPreview, "\n"))
		if txt != "" {
			if curNum != "" {
				byNum[curNum] = txt
			}
			if curLabel != "" {
				byLabel[curLabel] = txt
			}
		}
		curNum = ""
		curLabel = ""
		curPreview = nil
	}
	inPreview := false
	for _, line := range lines {
		if m := rePiPreviewHeader.FindStringSubmatch(strings.TrimSpace(line)); m != nil {
			flushPreview()
			inPreview = true
			curNum = m[1]
			curLabel = strings.TrimSpace(m[2])
			continue
		}
		if inPreview {
			curPreview = append(curPreview, line)
		} else {
			mainLines = append(mainLines, line)
		}
	}
	flushPreview()
	return strings.TrimSpace(strings.Join(mainLines, "\n")), byNum, byLabel
}

func splitPiOptionLabelDesc(rest string) (string, string) {
	for _, sep := range []string{" — ", " – "} {
		if idx := strings.Index(rest, sep); idx > 0 {
			return strings.TrimSpace(rest[:idx]), strings.TrimSpace(rest[idx+len(sep):])
		}
	}
	return strings.TrimSpace(rest), ""
}

func isPiCustomPlaceholderOption(label string) bool {
	lower := strings.ToLower(strings.TrimSpace(label))
	return lower == "type something." ||
		lower == "type something" ||
		strings.HasPrefix(lower, "type your own") ||
		strings.HasPrefix(lower, "other (type") ||
		lower == "自定义回答" ||
		lower == "输入其他内容"
}

func parsePiSelectQuestion(id, title, msgText string, options []string) (*sidekickv1.RuntimeQuestion, string) {
	header, body := splitPiHeaderAndBody(title, msgText)
	cleanQuestion, byNum, byLabel := extractPiPreviews(body)
	cleanQuestion = chooseNonEmpty(cleanQuestion, "请选择一项")
	if header == "" {
		header = "选择"
	}

	var opts []*sidekickv1.RuntimeRequestOption
	allowCustom := len(options) == 0
	for _, rawOpt := range options {
		num := ""
		rest := strings.TrimSpace(rawOpt)
		if m := rePiNumberedOption.FindStringSubmatch(rest); m != nil {
			num = m[1]
			rest = strings.TrimSpace(m[2])
		}
		label, desc := splitPiOptionLabelDesc(rest)
		if isPiCustomPlaceholderOption(label) {
			allowCustom = true
			continue
		}
		preview := ""
		if num != "" {
			preview = byNum[num]
		}
		if preview == "" {
			preview = byLabel[label]
		}
		opts = append(opts, &sidekickv1.RuntimeRequestOption{
			Id:          rawOpt,
			Label:       label,
			Description: desc,
			Preview:     preview,
		})
	}
	if len(opts) == 0 {
		allowCustom = true
	}

	q := &sidekickv1.RuntimeQuestion{
		Id:                id,
		Header:            header,
		Question:          cleanQuestion,
		Options:           opts,
		MultiSelect:       false,
		AllowCustomAnswer: allowCustom,
	}
	return q, chooseNonEmpty(cleanQuestion, "等待你的选择")
}

func parsePiInputQuestion(id, title, msgText, prefill, placeholder string) (*sidekickv1.RuntimeQuestion, string, bool) {
	header, body := splitPiHeaderAndBody(title, msgText)
	cleanBody, byNum, byLabel := extractPiPreviews(body)
	lowerBody := strings.ToLower(cleanBody)
	looksMulti := strings.Contains(placeholder, "1,3") ||
		strings.Contains(lowerBody, "comma-separated") ||
		strings.Contains(lowerBody, "; custom answer")

	lines := strings.Split(cleanBody, "\n")
	var questionLines []string
	var opts []*sidekickv1.RuntimeRequestOption
	seenOptions := false
	for _, line := range lines {
		trimmed := strings.TrimSpace(line)
		if m := rePiNumberedOption.FindStringSubmatch(trimmed); m != nil && looksMulti {
			seenOptions = true
			num := m[1]
			label, desc := splitPiOptionLabelDesc(m[2])
			if _, err := strconv.Atoi(num); err == nil && label != "" {
				preview := byNum[num]
				if preview == "" {
					preview = byLabel[label]
				}
				opts = append(opts, &sidekickv1.RuntimeRequestOption{
					Id:          num,
					Label:       label,
					Description: desc,
					Preview:     preview,
				})
				continue
			}
		}
		if seenOptions && trimmed != "" {
			l := strings.ToLower(trimmed)
			if strings.Contains(l, "comma-separated") || strings.Contains(l, "enter one or more") || strings.Contains(l, "leave empty") || strings.Contains(l, "submit empty") {
				continue
			}
		}
		if !seenOptions || trimmed == "" {
			questionLines = append(questionLines, line)
		} else {
			questionLines = append(questionLines, line)
		}
	}

	isMulti := looksMulti && len(opts) > 0
	qText := strings.TrimSpace(strings.Join(questionLines, "\n"))
	qText = chooseNonEmpty(qText, "请输入回答")
	if !isMulti && prefill != "" {
		qText = qText + "\n" + prefill
	}
	if header == "" {
		if isMulti {
			header = "多选"
		} else {
			header = "输入"
		}
	}
	q := &sidekickv1.RuntimeQuestion{
		Id:                id,
		Header:            header,
		Question:          qText,
		Options:           opts,
		MultiSelect:       isMulti,
		AllowCustomAnswer: true,
	}
	reqTitle := "等待你的回答"
	if isMulti {
		reqTitle = "等待你的选择"
	}
	return q, reqTitle, isMulti
}

func extractToolFromConfirmTitle(title string) string {
	t := strings.TrimSpace(title)
	t = strings.TrimPrefix(t, "允许执行 ")
	t = strings.TrimPrefix(t, "Allow ")
	t = strings.TrimSuffix(t, "？")
	t = strings.TrimSuffix(t, "?")
	return strings.TrimSpace(t)
}
