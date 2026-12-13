package runtime

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type acpPendingCall struct {
	ch chan jsonRPCResponse
}

type acpServerReq struct {
	form     *inputForm
	rpcID    json.RawMessage
	method   string
	toolName string
	options  map[string]string // normalized decision -> ACP optionId
}

type acpConfigOpt struct {
	ID           string
	Category     string
	CurrentValue string
	Options      []struct {
		Value string
		Name  string
	}
}

type acpToolMeta struct {
	name  string
	input string
}

type acpReplayMessageState struct {
	block    int
	id       string
	seq      uint64
	role     sidekickv1.Role
	thinking string
	text     string
}

type acpRPCSession struct {
	*sessionBase
	proc   *stdioProc
	cancel context.CancelFunc

	rpcSeq  atomic.Int64
	rpcMu   sync.Mutex
	pending map[string]*acpPendingCall

	sessionID string
	optMu     sync.Mutex
	configOps []acpConfigOpt

	srvMu   sync.Mutex
	srvReqs map[string]acpServerReq

	streamMu      sync.Mutex
	curThinking   strings.Builder
	curText       strings.Builder
	curStatus     string
	toolCallSeq   map[string]uint64
	toolResultSeq map[string]uint64
	toolMeta      map[string]acpToolMeta
	toolLastEmit  map[string]time.Time

	turnMu        sync.Mutex
	inFlight      int
	queuedPrompts []string

	replayMu        sync.Mutex
	replaying       bool
	captureReplay   bool
	replayMessages  map[string]*acpReplayMessageState
	replayAnonRole  string
	replayAnonIndex int
	replayBlock     int

	usagePath    string
	hasLiveUsage bool
	usageMu      sync.Mutex
	ctxUsage     *sidekickv1.ContextUsage
	modelCtxWins map[string]uint64
	seenCostIDs  map[string]bool
}

func startACPRPC(ctx context.Context, spec StartSpec) (*acpRPCSession, error) {
	bin := "agy"
	args := []string{"acp"}
	switch spec.Tool {
	case "devin":
		bin = "devin"
	case "grok":
		bin = "grok"
		args = []string{"agent", "stdio"}
	case "opencode":
		bin = "opencode"
	}
	proc, err := startStdioProc(ctx, spec, bin, args, nil)
	if err != nil {
		return nil, err
	}

	initialMode := spec.DefaultRuntimeMode
	if initialMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		initialMode = sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s := &acpRPCSession{
		usagePath:     spec.ResumePath,
		sessionBase:   newSessionBase(spec, initialMode),
		proc:          proc,
		cancel:        cancel,
		pending:       make(map[string]*acpPendingCall),
		srvReqs:       make(map[string]acpServerReq),
		toolCallSeq:   make(map[string]uint64),
		toolResultSeq: make(map[string]uint64),
		toolMeta:      make(map[string]acpToolMeta),
		toolLastEmit:  make(map[string]time.Time),
		modelCtxWins:  make(map[string]uint64),
		seenCostIDs:   make(map[string]bool),
	}
	s.runtimePID = proc.cmd.Process.Pid
	s.cfg.SupportsSteer = true
	s.cfg.SupportsMidTurnConfig = true

	go func() {
		proc.readLines(runCtx, s.handleLine)
		s.failPending()
		s.markClosed(bin + " acp exited")
	}()

	initCtx, initCancel := context.WithTimeout(ctx, 15*time.Second)
	defer initCancel()

	if _, err := s.call(initCtx, "initialize", map[string]any{
		"protocolVersion": 1,
		"clientCapabilities": map[string]any{
			"fs":       map[string]any{"readTextFile": false, "writeTextFile": false},
			"terminal": false,
		},
		"clientInfo": map[string]any{"name": "sidekick", "version": "0.1.0"},
	}); err != nil {
		_ = s.Close()
		return nil, fmt.Errorf("%s acp initialize: %w", bin, err)
	}

	if spec.Tool == "grok" {
		if _, err := s.call(initCtx, "authenticate", map[string]any{"methodId": "cached_token"}); err != nil {
			_ = s.Close()
			return nil, fmt.Errorf("%s acp authenticate: %w", bin, err)
		}
	}

	// Antigravity only returns the full session setup (models + configOptions) from
	// session/resume once the client completes the ACP handshake with this notification;
	// without it resume (and the model picker) only ever sees the mode option.
	if spec.Tool == "antigravity" {
		_ = s.notify("initialized", map[string]any{})
	}

	if spec.ResumeConvID != "" {
		s.beginReplayCapture(len(spec.InitialMessages) == 0)
		resp, loadErr := s.call(initCtx, "session/load", map[string]any{
			"sessionId":  spec.ResumeConvID,
			"cwd":        spec.Cwd,
			"mcpServers": []any{},
		})
		s.endReplayCapture()
		if loadErr != nil {
			_ = s.Close()
			return nil, fmt.Errorf("%s acp session/load %q: %w", bin, spec.ResumeConvID, loadErr)
		}
		s.applySessionSetupResult(spec.ResumeConvID, resp.Result)
		if spec.Tool == "opencode" {
			s.restoreOpenCodeUsage(initCtx)
		}
		if spec.Tool == "antigravity" {
			if s.Config().GetContextUsage() == nil {
				if _, _, u := ReadAntigravityTranscriptSnapshot(spec.ResumeConvID); u != nil {
					s.setContextUsage(u)
				}
			}
			go s.RefreshUsage(context.Background())
		}
		return s, nil
	}

	resp, err := s.call(initCtx, "session/new", map[string]any{
		"cwd":        spec.Cwd,
		"mcpServers": []any{},
	})
	if err != nil {
		_ = s.Close()
		return nil, fmt.Errorf("%s acp session/new: %w", bin, err)
	}
	s.applySessionSetupResult("", resp.Result)
	// Antigravity's session/new returns no model info at all (only modes and a mode
	// option), leaving the client with an empty model picker. Fetch the full setup via
	// session/resume in the background so the session itself starts immediately.
	if spec.Tool == "antigravity" && len(s.Config().GetAvailableModels()) == 0 {
		if sid := s.currentSessionID(); sid != "" {
			go s.fetchAntigravityModelsViaResume(sid, spec.Cwd)
		}
	}
	if spec.Tool == "antigravity" {
		go s.RefreshUsage(context.Background())
	}
	return s, nil
}

// fetchAntigravityModelsViaResume fills in the model list that Antigravity's session/new
// omits. session/resume on the just-created session returns the full models +
// configOptions, but only once agy has processed the initialized notification and
// finished fetching the account's models — both asynchronous — so retry with backoff in
// the background instead of delaying the session start. The populated list reaches
// clients through the usual config-change event. Best-effort: giving up leaves the
// session usable with whatever the initial result provided.
func (s *acpRPCSession) fetchAntigravityModelsViaResume(sessionID, cwd string) {
	ctx, cancel := withBoundedTimeout(context.Background(), 120*time.Second)
	defer cancel()
	backoff := 200 * time.Millisecond
	for s.proc.alive() {
		resumed, err := s.call(ctx, "session/resume", map[string]any{
			"sessionId":  sessionID,
			"cwd":        cwd,
			"mcpServers": []any{},
		})
		if err != nil {
			return
		}
		if len(resumed.Result) > 0 {
			s.applySessionSetupResult(sessionID, resumed.Result)
			if len(s.Config().GetAvailableModels()) > 0 {
				return
			}
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(backoff):
		}
		backoff = min(backoff*2, 3*time.Second)
	}
}

func (s *acpRPCSession) Close() error {
	s.cancel()
	s.cancelPendingRequests()
	s.failPending()
	err := s.proc.close()
	s.markClosed("session stopped")
	return err
}

func (s *acpRPCSession) notify(method string, params any) error {
	return s.proc.writeLine(map[string]any{
		"jsonrpc": "2.0",
		"method":  method,
		"params":  params,
	})
}

func (s *acpRPCSession) call(ctx context.Context, method string, params any) (jsonRPCResponse, error) {
	idNum := s.rpcSeq.Add(1)
	idKey := strconv.FormatInt(idNum, 10)
	waiter := &acpPendingCall{ch: make(chan jsonRPCResponse, 1)}
	s.rpcMu.Lock()
	s.pending[idKey] = waiter
	s.rpcMu.Unlock()

	if err := s.proc.writeLine(map[string]any{
		"jsonrpc": "2.0",
		"id":      idNum,
		"method":  method,
		"params":  params,
	}); err != nil {
		s.rpcMu.Lock()
		delete(s.pending, idKey)
		s.rpcMu.Unlock()
		return jsonRPCResponse{}, err
	}

	select {
	case resp, ok := <-waiter.ch:
		if !ok {
			return jsonRPCResponse{}, errors.New("acp connection closed")
		}
		if resp.Error != nil {
			return resp, fmt.Errorf("%s: %s", method, resp.Error.Message)
		}
		return resp, nil
	case <-ctx.Done():
		s.rpcMu.Lock()
		delete(s.pending, idKey)
		s.rpcMu.Unlock()
		return jsonRPCResponse{}, ctx.Err()
	}
}

func (s *acpRPCSession) failPending() {
	s.rpcMu.Lock()
	for k, w := range s.pending {
		close(w.ch)
		delete(s.pending, k)
	}
	s.rpcMu.Unlock()
}

func (s *acpRPCSession) beginReplayCapture(capture bool) {
	s.replayMu.Lock()
	s.replaying = true
	s.captureReplay = capture
	s.replayMessages = make(map[string]*acpReplayMessageState)
	s.replayAnonRole = ""
	s.replayAnonIndex = 0
	s.replayBlock = 0
	s.replayMu.Unlock()
}

func (s *acpRPCSession) endReplayCapture() {
	s.replayMu.Lock()
	s.replaying = false
	s.captureReplay = false
	s.replayMessages = nil
	s.replayAnonRole = ""
	s.replayAnonIndex = 0
	s.replayBlock = 0
	s.replayMu.Unlock()
}

func (s *acpRPCSession) replayInProgress() bool {
	s.replayMu.Lock()
	defer s.replayMu.Unlock()
	return s.replaying
}

func (s *acpRPCSession) replayCaptureEnabled() bool {
	s.replayMu.Lock()
	defer s.replayMu.Unlock()
	return s.replaying && s.captureReplay
}

func acpReplayParts(st *acpReplayMessageState) []*sidekickv1.Part {
	var parts []*sidekickv1.Part
	if st.thinking != "" {
		parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: st.thinking}}})
	}
	if st.text != "" {
		parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: st.text}}})
	}
	return parts
}

func (s *acpRPCSession) recordReplayText(updateType, messageID, text string) {
	if text == "" {
		return
	}
	role := sidekickv1.Role_ROLE_ASSISTANT
	roleKey := "assistant"
	if updateType == "user_message_chunk" {
		role = sidekickv1.Role_ROLE_USER
		roleKey = "user"
	}

	s.replayMu.Lock()
	defer s.replayMu.Unlock()
	if !s.replaying || !s.captureReplay {
		return
	}
	key := messageID
	if key != "" {
		key = roleKey + ":" + key
	} else {
		if s.replayAnonRole != roleKey {
			s.replayAnonIndex++
			s.replayAnonRole = roleKey
		}
		key = fmt.Sprintf("replay-anon-%s-%d", roleKey, s.replayAnonIndex)
	}

	st, ok := s.replayMessages[key]
	// Some providers reuse one assistant id for every step in a turn.
	if ok && st.block != s.replayBlock {
		ok = false
		messageID = ""
	}
	if !ok {
		st = &acpReplayMessageState{role: role, block: s.replayBlock}
	}
	if updateType == "agent_thought_chunk" {
		st.thinking += text
	} else {
		st.text += text
	}
	parts := acpReplayParts(st)
	if len(parts) == 0 {
		return
	}
	if !ok {
		msgID := messageID
		if msg := s.appendMessage(role, msgID, "", parts...); msg != nil {
			st.seq, st.id = msg.Seq, msg.Id
			s.replayMessages[key] = st
		}
		return
	}
	s.updateMessage(st.seq, role, st.id, "", parts...)
}

// currentSessionID reads s.sessionID under s.mu; the field is written by
// applySessionSetupResult (start path, read loop, and the antigravity resume
// fallback goroutine) while other goroutines read it.
func (s *acpRPCSession) currentSessionID() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.sessionID
}

func (s *acpRPCSession) applySessionSetupResult(fallbackID string, raw json.RawMessage) {
	var parsed struct {
		SessionID string `json:"sessionId"`
		Models    *struct {
			CurrentModelID  string `json:"currentModelId"`
			AvailableModels []struct {
				ModelID string `json:"modelId"`
				ID      string `json:"id"`
				Name    string `json:"name"`
				Meta    *struct {
					TotalContextTokens uint64 `json:"totalContextTokens"`
				} `json:"_meta"`
			} `json:"availableModels"`
		} `json:"models"`
		ConfigOptions []struct {
			ID           string `json:"id"`
			Category     string `json:"category"`
			CurrentValue string `json:"currentValue"`
			Options      []struct {
				Value string `json:"value"`
				Name  string `json:"name"`
			} `json:"options"`
		} `json:"configOptions"`
	}
	_ = json.Unmarshal(raw, &parsed)
	if sid := chooseNonEmpty(parsed.SessionID, fallbackID); sid != "" {
		s.mu.Lock()
		s.sessionID = sid
		s.mu.Unlock()
		s.setConversationID(sid)
	}

	var stored []acpConfigOpt
	var curModel, curThought string
	var thoughtLevels []string
	var models []*sidekickv1.ModelOption
	hasConfigOptions := len(parsed.ConfigOptions) > 0
	hasThoughtOpt := false

	for _, co := range parsed.ConfigOptions {
		opt := acpConfigOpt{ID: co.ID, Category: strings.ToLower(co.Category), CurrentValue: co.CurrentValue}
		for _, o := range co.Options {
			opt.Options = append(opt.Options, struct {
				Value string
				Name  string
			}{Value: o.Value, Name: o.Name})
		}
		stored = append(stored, opt)
		switch opt.Category {
		case "thought_level", "thinking":
			hasThoughtOpt = true
			curThought = co.CurrentValue
			for _, o := range co.Options {
				thoughtLevels = append(thoughtLevels, o.Value)
			}
		case "model":
			curModel = co.CurrentValue
			for _, o := range co.Options {
				models = append(models, &sidekickv1.ModelOption{
					Id:        o.Value,
					Provider:  s.tool,
					Name:      chooseNonEmpty(o.Name, o.Value),
					Reasoning: true,
					Current:   o.Value == co.CurrentValue,
				})
			}
		}
	}

	if parsed.Models != nil {
		s.recordACPModelContextWindows(parsed.Models.AvailableModels)
	}
	if len(models) == 0 && parsed.Models != nil {
		curModel = chooseNonEmpty(curModel, parsed.Models.CurrentModelID)
		for _, m := range parsed.Models.AvailableModels {
			id := chooseNonEmpty(m.ModelID, m.ID)
			if id == "" {
				continue
			}
			models = append(models, &sidekickv1.ModelOption{
				Id:             id,
				Provider:       s.tool,
				Name:           chooseNonEmpty(m.Name, id),
				Reasoning:      len(thoughtLevels) > 0,
				ThinkingLevels: thoughtLevels,
				Current:        id == curModel,
			})
		}
	}

	s.optMu.Lock()
	if len(stored) > 0 {
		s.configOps = stored
	}
	s.optMu.Unlock()

	s.mu.Lock()
	if curModel != "" {
		s.cfg.Model = curModel
	}
	if hasConfigOptions {
		if hasThoughtOpt {
			if curThought != "" {
				s.cfg.ThinkingLevel = curThought
			}
			s.cfg.AvailableThinkingLevels = thoughtLevels
		} else {
			s.cfg.ThinkingLevel = ""
			s.cfg.AvailableThinkingLevels = nil
		}
	} else {
		if curThought != "" {
			s.cfg.ThinkingLevel = curThought
		}
		if len(thoughtLevels) > 0 {
			s.cfg.AvailableThinkingLevels = thoughtLevels
		}
	}
	if len(models) > 0 {
		for _, m := range models {
			isCur := m.Current || (curModel != "" && m.Id == curModel)
			if isCur {
				if hasConfigOptions && !hasThoughtOpt {
					m.Reasoning = false
					m.ThinkingLevels = nil
				} else if len(thoughtLevels) > 0 {
					m.Reasoning = true
					m.ThinkingLevels = thoughtLevels
				}
			} else if len(m.ThinkingLevels) == 0 && len(thoughtLevels) > 0 {
				m.ThinkingLevels = thoughtLevels
				m.Reasoning = true
			}
		}
		s.cfg.AvailableModels = models
	} else if len(s.cfg.AvailableModels) > 0 && hasConfigOptions {
		activeID := chooseNonEmpty(curModel, s.cfg.Model)
		for _, m := range s.cfg.AvailableModels {
			m.Current = m.Id == activeID
			if m.Current {
				if hasThoughtOpt {
					m.Reasoning = len(thoughtLevels) > 0
					m.ThinkingLevels = append([]string(nil), thoughtLevels...)
				} else {
					m.Reasoning = false
					m.ThinkingLevels = nil
				}
			}
		}
	}
	s.emitConfigLocked()
	s.mu.Unlock()
}

func (s *acpRPCSession) findConfigID(cats ...string) string {
	s.optMu.Lock()
	defer s.optMu.Unlock()
	for _, c := range cats {
		for _, opt := range s.configOps {
			if opt.Category == c {
				return opt.ID
			}
		}
	}
	return ""
}

func (s *acpRPCSession) SetConfig(ctx context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	if req == nil {
		return s.Config(), nil
	}
	nextModel := strings.TrimSpace(req.Model)
	nextThinking := strings.TrimSpace(req.ThinkingLevel)
	nextMode := req.RuntimeMode

	s.mu.Lock()
	modelChanged := nextModel != "" && nextModel != s.cfg.Model
	thinkingChanged := nextThinking != "" && nextThinking != s.cfg.ThinkingLevel
	if nextModel != "" {
		s.cfg.Model = nextModel
		for _, opt := range s.cfg.AvailableModels {
			opt.Current = opt.Id == nextModel
		}
	}
	if nextThinking != "" {
		s.cfg.ThinkingLevel = nextThinking
	}
	if nextMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		s.cfg.RuntimeMode = nextMode
	}
	s.emitConfigLocked()
	s.mu.Unlock()
	sid := s.currentSessionID()

	if modelChanged && sid != "" {
		cctx, cancel := withBoundedTimeout(ctx, 10*time.Second)
		defer cancel()
		if cid := s.findConfigID("model"); cid != "" {
			if resp, err := s.call(cctx, "session/set_config_option", map[string]any{
				"sessionId": sid,
				"configId":  cid,
				"value":     nextModel,
			}); err == nil && len(resp.Result) > 0 {
				s.applySessionSetupResult(sid, resp.Result)
			}
		} else {
			_, _ = s.call(cctx, "session/set_model", map[string]any{
				"sessionId": sid,
				"modelId":   nextModel,
			})
		}
		if thinkingChanged {
			if cid := s.findConfigID("thought_level", "thinking"); cid != "" {
				if resp, err := s.call(cctx, "session/set_config_option", map[string]any{
					"sessionId": sid,
					"configId":  cid,
					"value":     nextThinking,
				}); err == nil && len(resp.Result) > 0 {
					s.applySessionSetupResult(sid, resp.Result)
				}
			}
		}
	} else if thinkingChanged && sid != "" {
		if cid := s.findConfigID("thought_level", "thinking"); cid != "" {
			cctx, cancel := withBoundedTimeout(ctx, 10*time.Second)
			defer cancel()
			if resp, err := s.call(cctx, "session/set_config_option", map[string]any{
				"sessionId": sid,
				"configId":  cid,
				"value":     nextThinking,
			}); err == nil && len(resp.Result) > 0 {
				s.applySessionSetupResult(sid, resp.Result)
			}
		}
	}
	return s.Config(), nil
}

func (s *acpRPCSession) SendPrompt(ctx context.Context, text string) error {
	s.stopping.Store(false)
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return nil
	}
	if q, ok := isBtwCommand(trimmed); ok {
		s.handleOutOfBandBtw(trimmed, q)
		return nil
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
	model := s.Config().GetModel()

	// Native steer semantics: both devin and agy accept session/prompt while a
	// turn is active — the message is injected into the running turn at the
	// agent's next safe point (devin changelog: "a message typed while Devin is
	// working is handed to the running turn ... with nothing cancelled"; agy's
	// task service exposes a SteerTask RPC). Interrupting first would destroy
	// the in-flight work, so never cancel here. If an agent ever rejects a
	// concurrent prompt, runPrompt falls back to a local queue that is drained
	// when the current turn finishes.
	s.turnMu.Lock()
	midTurn := s.inFlight > 0
	s.inFlight++
	s.turnMu.Unlock()

	s.setRunning(true)
	s.streamMu.Lock()
	if !midTurn {
		s.curThinking.Reset()
		s.curText.Reset()
	}
	s.curStatus = "思考中…"
	if midTurn {
		s.curStatus = "已插队引导…"
	}
	draft := &sidekickv1.StreamingDraft{
		Active:   true,
		Thinking: strings.TrimSpace(s.curThinking.String()),
		Text:     s.curText.String(),
		Status:   s.curStatus,
		Model:    model,
	}
	s.streamMu.Unlock()
	s.updateDraftCoalesced(draft)

	go s.runPrompt(trimmed)
	return nil
}

func (s *acpRPCSession) Compact(_ context.Context, instructions string) error {
	model := s.Config().GetModel()
	trimmed := strings.TrimSpace(instructions)
	if _, _, err := s.beginCompact(model, trimmed); err != nil {
		return err
	}
	cmd := "/compact"
	if trimmed != "" {
		cmd = "/compact " + trimmed
	}
	s.turnMu.Lock()
	s.inFlight++
	s.turnMu.Unlock()
	go s.runPrompt(cmd)
	return nil
}

func (s *acpRPCSession) RefreshUsage(ctx context.Context) {
	if s.tool != "antigravity" {
		if s.tool == "opencode" {
			s.restoreOpenCodeUsage(ctx)
		}
		s.refreshProviderQuota(ctx)
		return
	}
	q := fetchAntigravityQuota(ctx, s.cmdFactory, s.cwd, s.Config().GetModel(), 15*time.Second)
	if q != nil {
		s.setQuota(q)
	}
}

func (s *acpRPCSession) applyContextUsageUpdate(used, size uint64) {
	if used == 0 && size == 0 {
		return
	}
	s.usageMu.Lock()
	cur := &sidekickv1.ContextUsage{Percent: -1}
	if s.ctxUsage != nil {
		cur.InputTokens = s.ctxUsage.InputTokens
		cur.OutputTokens = s.ctxUsage.OutputTokens
		cur.CacheReadTokens = s.ctxUsage.CacheReadTokens
		cur.CacheWriteTokens = s.ctxUsage.CacheWriteTokens
		cur.MaxTokens = s.ctxUsage.MaxTokens
	}
	cur.UsedTokens = used
	s.hasLiveUsage = true
	if size > 0 {
		cur.MaxTokens = size
	}
	cur.Percent = computeContextPercent(cur.UsedTokens, cur.MaxTokens)
	s.ctxUsage = cur
	s.usageMu.Unlock()
	s.setContextUsage(cur)
}

type grokUsagePayload struct {
	InputTokens         uint64 `json:"inputTokens"`
	OutputTokens        uint64 `json:"outputTokens"`
	CachedReadTokens    uint64 `json:"cachedReadTokens"`
	CacheCreationTokens uint64 `json:"cacheCreationTokens"`
	TotalTokens         uint64 `json:"totalTokens"`
	CostUsdTicks        uint64 `json:"costUsdTicks"`
}

func (s *acpRPCSession) recordACPModelContextWindows(models []struct {
	ModelID string `json:"modelId"`
	ID      string `json:"id"`
	Name    string `json:"name"`
	Meta    *struct {
		TotalContextTokens uint64 `json:"totalContextTokens"`
	} `json:"_meta"`
}) {
	if len(models) == 0 {
		return
	}
	s.usageMu.Lock()
	if s.modelCtxWins == nil {
		s.modelCtxWins = make(map[string]uint64)
	}
	for _, m := range models {
		id := chooseNonEmpty(m.ModelID, m.ID)
		if id != "" && m.Meta != nil && m.Meta.TotalContextTokens > 0 {
			s.modelCtxWins[id] = m.Meta.TotalContextTokens
		}
	}
	s.usageMu.Unlock()
}

func (s *acpRPCSession) lookupModelContextWindowLocked(modelID string) uint64 {
	if w := s.modelCtxWins[strings.TrimSpace(modelID)]; w > 0 {
		return w
	}
	if s.tool == "opencode" {
		return 0
	}
	for _, w := range s.modelCtxWins {
		if w > 0 {
			return w
		}
	}
	if s.tool == "grok" {
		return 256_000
	}
	if s.tool == "antigravity" {
		return inferAntigravityContextWindow(modelID)
	}
	return 0
}

func (s *acpRPCSession) applyGrokUsage(promptID string, totalHint uint64, u *grokUsagePayload) {
	if u == nil && totalHint == 0 {
		return
	}
	var in, out, cacheRead, cacheWrite, total, costTicks uint64
	if u != nil {
		in = u.InputTokens
		out = u.OutputTokens
		cacheRead = u.CachedReadTokens
		cacheWrite = u.CacheCreationTokens
		total = u.TotalTokens
		costTicks = u.CostUsdTicks
	}
	if total == 0 {
		total = totalHint
	}
	if total == 0 {
		total = in + out
	}
	if total == 0 && in == 0 && out == 0 {
		return
	}
	modelID := s.Config().GetModel()
	s.usageMu.Lock()
	cur := &sidekickv1.ContextUsage{Percent: -1}
	if s.ctxUsage != nil {
		cur.MaxTokens = s.ctxUsage.MaxTokens
		cur.CostUsd = s.ctxUsage.CostUsd
		cur.HasCost = s.ctxUsage.HasCost
	}
	cur.UsedTokens = total
	cur.InputTokens = in
	cur.OutputTokens = out
	cur.CacheReadTokens = cacheRead
	cur.CacheWriteTokens = cacheWrite
	if cur.MaxTokens == 0 {
		cur.MaxTokens = s.lookupModelContextWindowLocked(modelID)
	}
	if costTicks > 0 {
		key := strings.TrimSpace(promptID)
		alreadySeen := key != "" && s.seenCostIDs[key]
		if !alreadySeen {
			if key != "" {
				if s.seenCostIDs == nil {
					s.seenCostIDs = make(map[string]bool)
				}
				s.seenCostIDs[key] = true
			}
			cur.CostUsd += float64(costTicks) / 1e10
			cur.HasCost = true
		}
	}
	cur.Percent = computeContextPercent(cur.UsedTokens, cur.MaxTokens)
	s.ctxUsage = cur
	s.usageMu.Unlock()
	s.setContextUsage(cur)
}

func (s *acpRPCSession) applyPromptUsage(raw json.RawMessage) {
	if len(raw) == 0 {
		return
	}
	var res struct {
		Usage *struct {
			InputTokens       uint64 `json:"inputTokens"`
			OutputTokens      uint64 `json:"outputTokens"`
			CachedReadTokens  uint64 `json:"cachedReadTokens"`
			CachedWriteTokens uint64 `json:"cachedWriteTokens"`
			TotalTokens       uint64 `json:"totalTokens"`
		} `json:"usage"`
		Meta *struct {
			PromptID    string            `json:"promptId"`
			TotalTokens uint64            `json:"totalTokens"`
			Usage       *grokUsagePayload `json:"usage"`
		} `json:"_meta"`
	}
	if json.Unmarshal(raw, &res) != nil {
		return
	}
	if res.Meta != nil && (res.Meta.Usage != nil || res.Meta.TotalTokens > 0) {
		s.applyGrokUsage(res.Meta.PromptID, res.Meta.TotalTokens, res.Meta.Usage)
		return
	}
	if res.Usage == nil {
		return
	}
	u := res.Usage
	total := u.TotalTokens
	if total == 0 {
		total = u.InputTokens + u.OutputTokens
	}
	if total == 0 && u.InputTokens == 0 && u.OutputTokens == 0 {
		return
	}
	modelID := s.Config().GetModel()
	s.usageMu.Lock()
	cur := &sidekickv1.ContextUsage{Percent: -1}
	if s.ctxUsage != nil {
		cur.UsedTokens = s.ctxUsage.UsedTokens
		cur.MaxTokens = s.ctxUsage.MaxTokens
		cur.CostUsd = s.ctxUsage.CostUsd
		cur.HasCost = s.ctxUsage.HasCost
	}
	cur.InputTokens = u.InputTokens
	cur.OutputTokens = u.OutputTokens
	cur.CacheReadTokens = u.CachedReadTokens
	cur.CacheWriteTokens = u.CachedWriteTokens
	if cur.UsedTokens == 0 || (s.tool == "opencode" && !s.hasLiveUsage) {
		cur.UsedTokens = total
	}
	if cur.MaxTokens == 0 {
		cur.MaxTokens = s.lookupModelContextWindowLocked(modelID)
	}
	cur.Percent = computeContextPercent(cur.UsedTokens, cur.MaxTokens)
	s.ctxUsage = cur
	s.usageMu.Unlock()
	s.setContextUsage(cur)
}

func (s *acpRPCSession) runPrompt(text string) {
	resp, err := s.call(context.Background(), "session/prompt", map[string]any{
		"sessionId": s.currentSessionID(),
		"prompt":    []map[string]any{{"type": "text", "text": text}},
	})
	if err == nil {
		s.applyPromptUsage(resp.Result)
	}
	if s.isCompactActive() {
		if err != nil && isACPBusyError(err) {
			s.turnMu.Lock()
			s.queuedPrompts = append(s.queuedPrompts, text)
			s.turnMu.Unlock()
			s.finishOnePrompt()
			return
		}
		s.streamMu.Lock()
		s.curThinking.Reset()
		s.curText.Reset()
		s.curStatus = ""
		s.streamMu.Unlock()
		var compactErr string
		if err != nil {
			compactErr = err.Error()
		}
		s.finishCompact(s.Config().GetModel(), compactErr, s.Config().GetContextUsage().GetUsedTokens())
		s.finishOnePrompt()
		return
	}
	if err != nil {
		if isACPBusyError(err) {
			// Agent cannot accept concurrent prompts: hold the message locally and
			// send it once the active turn finishes. The user message is already
			// rendered, so this stays honest — it just starts as a new turn later.
			s.turnMu.Lock()
			s.queuedPrompts = append(s.queuedPrompts, text)
			s.turnMu.Unlock()
		} else if !isACPCancelledError(err) {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", "", &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "[发送失败] " + err.Error()}},
			})
		}
	}
	s.finishOnePrompt()
}

func isACPBusyError(err error) bool {
	if err == nil {
		return false
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "in progress") ||
		strings.Contains(msg, "busy") ||
		strings.Contains(msg, "already active") ||
		strings.Contains(msg, "concurrent")
}

func isACPCancelledError(err error) bool {
	if err == nil {
		return false
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "cancel") ||
		strings.Contains(msg, "-32800") ||
		strings.Contains(msg, "abort")
}

func (s *acpRPCSession) finishOnePrompt() {
	s.turnMu.Lock()
	if s.inFlight > 0 {
		s.inFlight--
	}
	if s.inFlight > 0 {
		// Another prompt is still being steered/executed; the turn continues.
		s.turnMu.Unlock()
		return
	}
	if len(s.queuedPrompts) > 0 {
		// Drain locally queued prompts one at a time now that the agent is idle.
		next := s.queuedPrompts[0]
		s.queuedPrompts = s.queuedPrompts[1:]
		s.inFlight++
		s.turnMu.Unlock()
		s.streamMu.Lock()
		s.curStatus = "已插队执行…"
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  s.Config().GetModel(),
			Status: "已插队执行…",
		})
		go s.runPrompt(next)
		return
	}
	s.turnMu.Unlock()
	s.finalizePromptTurn()
}

// ACP sends text as deltas without an end-of-message event. A new tool call
// seals the preceding block, but does not finish the running prompt.
func (s *acpRPCSession) commitACPBlock(model, nextStatus string) {
	s.streamMu.Lock()
	thinking := strings.TrimSpace(s.curThinking.String())
	txt := strings.TrimSpace(s.curText.String())
	s.curThinking.Reset()
	s.curText.Reset()
	s.curStatus = nextStatus
	s.streamMu.Unlock()

	var parts []*sidekickv1.Part
	if thinking != "" {
		parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: thinking}}})
	}
	if txt != "" {
		parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}})
	}
	if len(parts) > 0 {
		s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", model, parts...)
	}
}

func (s *acpRPCSession) finalizePromptTurn() {
	model := s.currentModel()
	s.commitACPBlock(model, "")
	s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: model})
	s.flushDraftNow()
	s.setRunning(false)
}

func (s *acpRPCSession) cancelPendingRequests() {
	s.srvMu.Lock()
	if len(s.srvReqs) == 0 {
		s.srvMu.Unlock()
		return
	}
	reqs := make(map[string]acpServerReq, len(s.srvReqs))
	for id, sr := range s.srvReqs {
		reqs[id] = sr
		delete(s.srvReqs, id)
	}
	s.srvMu.Unlock()

	for reqID, sr := range reqs {
		s.resolveRequest(reqID)
		var rawID any
		_ = json.Unmarshal(sr.rpcID, &rawID)
		var result any
		if sr.method == "session/request_permission" {
			result = map[string]any{"outcome": map[string]any{"outcome": "cancelled"}}
		} else {
			result = map[string]any{"action": "cancel"}
		}
		_ = s.proc.writeLine(map[string]any{
			"jsonrpc": "2.0",
			"id":      rawID,
			"result":  result,
		})
	}
}

func (s *acpRPCSession) Interrupt(_ context.Context) error {
	// A user-initiated stop also discards locally queued fallback prompts:
	// interrupt means "stop everything", not "finish this turn then keep going".
	s.turnMu.Lock()
	s.queuedPrompts = nil
	inFlight := s.inFlight
	s.turnMu.Unlock()

	s.cancelPendingRequests()

	var notifyErr error
	if sid := s.currentSessionID(); sid != "" {
		// ACP defines session/cancel as a JSON-RPC notification (no id, no response).
		notifyErr = s.notify("session/cancel", map[string]any{"sessionId": sid})
	}

	if notifyErr == nil {
		// The agent confirms cancellation asynchronously (or not at all). Reflect the
		// stop immediately so the phone leaves "正在停止…" without waiting for it.
		s.stopping.Store(true)
		s.finalizePromptTurn()
		return nil
	}

	if inFlight > 0 {
		s.streamMu.Lock()
		s.curStatus = "正在停止…"
		thinking := strings.TrimSpace(s.curThinking.String())
		text := s.curText.String()
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active:   true,
			Thinking: thinking,
			Text:     text,
			Status:   "正在停止…",
			Model:    s.Config().GetModel(),
		})
		s.flushDraftNow()
	} else if s.Config().GetIsRunning() {
		s.finalizePromptTurn()
	}
	return notifyErr
}

func (s *acpRPCSession) RespondRequest(_ context.Context, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.RequestId) == "" {
		return errors.New("missing request_id")
	}
	s.srvMu.Lock()
	sr, ok := s.srvReqs[req.RequestId]
	var result any
	if sr.form != nil {
		r, err := sr.form.result(req)
		if err != nil {
			s.srvMu.Unlock()
			return err
		}
		result = r
	}
	delete(s.srvReqs, req.RequestId)
	s.srvMu.Unlock()
	if !ok {
		return fmt.Errorf("request %s not found", req.RequestId)
	}

	var autoApproveOthers []struct {
		reqID string
		sr    acpServerReq
	}
	if sr.method == "session/request_permission" {
		if req.Cancelled || strings.EqualFold(req.Decision, "decline") || strings.EqualFold(req.Decision, "cancel") {
			if oid, ok := sr.options["decline"]; ok {
				result = map[string]any{"outcome": map[string]any{"outcome": "selected", "optionId": oid}}
			} else {
				result = map[string]any{"outcome": map[string]any{"outcome": "cancelled"}}
			}
		} else {
			if strings.EqualFold(req.Decision, "acceptForSession") {
				s.markToolApprovedForSession(sr.toolName)
				s.srvMu.Lock()
				for otherID, other := range s.srvReqs {
					if other.method == "session/request_permission" && s.isToolApprovedForSession(other.toolName) {
						delete(s.srvReqs, otherID)
						autoApproveOthers = append(autoApproveOthers, struct {
							reqID string
							sr    acpServerReq
						}{reqID: otherID, sr: other})
					}
				}
				s.srvMu.Unlock()
			}
			oid := sr.options[req.Decision]
			if oid == "" {
				oid = sr.options["accept"]
			}
			if oid == "" {
				for _, v := range sr.options {
					oid = v
					break
				}
			}
			if oid != "" {
				result = map[string]any{"outcome": map[string]any{"outcome": "selected", "optionId": oid}}
			} else {
				result = map[string]any{"outcome": map[string]any{"outcome": "cancelled"}}
			}
		}
	}

	s.resolveRequest(req.RequestId)
	var rawID any
	_ = json.Unmarshal(sr.rpcID, &rawID)
	err := s.proc.writeLine(map[string]any{
		"jsonrpc": "2.0",
		"id":      rawID,
		"result":  result,
	})
	for _, other := range autoApproveOthers {
		otherOid := chooseNonEmpty(other.sr.options["acceptForSession"], other.sr.options["accept"])
		if otherOid == "" {
			for _, v := range other.sr.options {
				otherOid = v
				break
			}
		}
		s.resolveRequest(other.reqID)
		var oRawID any
		_ = json.Unmarshal(other.sr.rpcID, &oRawID)
		var oRes any
		if otherOid != "" {
			oRes = map[string]any{"outcome": map[string]any{"outcome": "selected", "optionId": otherOid}}
		} else {
			oRes = map[string]any{"outcome": map[string]any{"outcome": "cancelled"}}
		}
		_ = s.proc.writeLine(map[string]any{
			"jsonrpc": "2.0",
			"id":      oRawID,
			"result":  oRes,
		})
	}
	return err
}

func (s *acpRPCSession) handleLine(raw []byte) {
	var msg jsonRPCResponse
	if json.Unmarshal(raw, &msg) != nil {
		return
	}
	hasID := len(msg.ID) > 0 && string(msg.ID) != "null"
	if hasID && msg.Method == "" {
		idKey := strings.Trim(string(msg.ID), `"`)
		s.rpcMu.Lock()
		w, ok := s.pending[idKey]
		if ok {
			delete(s.pending, idKey)
		}
		s.rpcMu.Unlock()
		if ok {
			w.ch <- msg
		}
		return
	}
	if hasID && msg.Method != "" {
		s.handleServerRequest(msg)
		return
	}
	switch msg.Method {
	case "session/update":
		s.handleSessionUpdate(msg.Params)
	case "_x.ai/models/update":
		var mp struct {
			AvailableModels []struct {
				ModelID string `json:"modelId"`
				ID      string `json:"id"`
				Name    string `json:"name"`
				Meta    *struct {
					TotalContextTokens uint64 `json:"totalContextTokens"`
				} `json:"_meta"`
			} `json:"availableModels"`
		}
		if json.Unmarshal(msg.Params, &mp) == nil {
			s.recordACPModelContextWindows(mp.AvailableModels)
		}
	case "_x.ai/session_notification":
		var np struct {
			Update struct {
				SessionUpdate string            `json:"sessionUpdate"`
				PromptID      string            `json:"prompt_id"`
				PromptIDCamel string            `json:"promptId"`
				Usage         *grokUsagePayload `json:"usage"`
			} `json:"update"`
		}
		if json.Unmarshal(msg.Params, &np) == nil && np.Update.SessionUpdate == "turn_completed" && np.Update.Usage != nil {
			s.applyGrokUsage(chooseNonEmpty(np.Update.PromptID, np.Update.PromptIDCamel), 0, np.Update.Usage)
		}
	}
}

func (s *acpRPCSession) upsertACPToolCall(callID, name, inputJSON string, status sidekickv1.ToolCallStatus) {
	if callID == "" {
		return
	}
	model := s.Config().GetModel()
	s.streamMu.Lock()
	seq := s.toolCallSeq[callID]
	meta := s.toolMeta[callID]
	// OpenCode can replace the tool title with a filename or a command
	// description. Keep the action stable as the same call receives updates.
	name = strings.TrimSpace(name)
	if s.tool == "opencode" {
		switch strings.ToLower(meta.name) {
		case "edit", "read", "write", "bash", "grep", "glob", "todowrite", "apply_patch":
			name = meta.name
		}
	}
	if name != "" {
		meta.name = name
	}
	inputJSON = strings.TrimSpace(inputJSON)
	if inputJSON != "" && inputJSON != "null" && (s.tool != "opencode" || inputJSON != "{}" || meta.input == "") {
		meta.input = inputJSON
	}
	effName := chooseNonEmpty(meta.name, "tool")
	effInput := chooseNonEmpty(meta.input, "{}")
	s.toolMeta[callID] = meta
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
			CallId:    callID,
			Name:      effName,
			InputJson: effInput,
			Status:    status,
		}},
	}
	if seq > 0 {
		if msg := s.updateMessage(seq, sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part); msg != nil && msg.Seq != seq {
			s.streamMu.Lock()
			s.toolCallSeq[callID] = msg.Seq
			s.streamMu.Unlock()
		}
		return
	}
	// A status update can introduce a call without a preceding tool_call.
	// Existing calls return above so late updates never split new text.
	s.replayMu.Lock()
	replaying := s.replaying
	if replaying {
		s.replayBlock++
	}
	s.replayMu.Unlock()
	if !replaying && !s.isCompactActive() {
		label := "正在执行 " + effName + "…"
		s.commitACPBlock(model, label)
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: true, Model: model, Status: label})
	}
	if msg := s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part); msg != nil {
		s.streamMu.Lock()
		s.toolCallSeq[callID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *acpRPCSession) upsertACPToolResult(callID, output string, isError bool) {
	if callID == "" {
		return
	}
	outStr := tailString(output, 16*1024)
	s.streamMu.Lock()
	seq := s.toolResultSeq[callID]
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
			CallId:  callID,
			Output:  outStr,
			IsError: isError,
		}},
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

func extractACPOutputText(rawOut, rawContent json.RawMessage) string {
	if s := strings.TrimSpace(string(rawOut)); s != "" && s != "null" {
		var str string
		if json.Unmarshal(rawOut, &str) == nil {
			return str
		}
		return s
	}
	if len(rawContent) == 0 || string(rawContent) == "null" {
		return ""
	}
	var single struct {
		Text string `json:"text"`
	}
	if json.Unmarshal(rawContent, &single) == nil && single.Text != "" {
		return single.Text
	}
	var items []struct {
		Text    string `json:"text"`
		Content *struct {
			Text string `json:"text"`
		} `json:"content"`
	}
	if json.Unmarshal(rawContent, &items) == nil {
		var parts []string
		for _, it := range items {
			if it.Text != "" {
				parts = append(parts, it.Text)
			} else if it.Content != nil && it.Content.Text != "" {
				parts = append(parts, it.Content.Text)
			}
		}
		return strings.Join(parts, "\n")
	}
	return ""
}

func (s *acpRPCSession) handleSessionUpdate(params json.RawMessage) {
	var rawEnv struct {
		Update json.RawMessage `json:"update"`
	}
	if json.Unmarshal(params, &rawEnv) != nil || len(rawEnv.Update) == 0 {
		return
	}
	var u struct {
		SessionUpdate string `json:"sessionUpdate"`
		MessageID     string `json:"messageId"`
		Meta          struct {
			ClientMessageID string          `json:"cognition.ai/clientMessageId"`
			SubagentContext json.RawMessage `json:"cognition.ai/subagent_context"`
		} `json:"_meta"`
		Content    json.RawMessage `json:"content"`
		ToolCallID string          `json:"toolCallId"`
		Title      string          `json:"title"`
		Kind       string          `json:"kind"`
		Status     string          `json:"status"`
		RawInput   json.RawMessage `json:"rawInput"`
		RawOutput  json.RawMessage `json:"rawOutput"`
		Used       uint64          `json:"used"`
		Size       uint64          `json:"size"`
	}
	if json.Unmarshal(rawEnv.Update, &u) != nil {
		return
	}
	replaying := s.replayInProgress()
	replayMessageID := u.MessageID
	if replayMessageID == "" {
		replayMessageID = u.Meta.ClientMessageID
	}
	model := s.currentModel()
	switch u.SessionUpdate {
	case "available_commands_update":
		var catalog struct {
			Commands []commandSpec `json:"availableCommands"`
		}
		if json.Unmarshal(rawEnv.Update, &catalog) == nil {
			s.replaceCommands(catalog.Commands)
		}
	case "user_message_chunk":
		if replaying {
			s.recordReplayText(u.SessionUpdate, replayMessageID, extractACPOutputText(nil, u.Content))
		}
	case "agent_thought_chunk":
		txt := extractACPOutputText(nil, u.Content)
		if replaying {
			s.recordReplayText(u.SessionUpdate, replayMessageID, txt)
		} else if txt != "" && !s.isCompactActive() {
			s.streamMu.Lock()
			s.curThinking.WriteString(txt)
			s.curStatus = "思考中…"
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    model,
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}
	case "agent_message_chunk":
		txt := extractACPOutputText(nil, u.Content)
		if replaying {
			s.recordReplayText(u.SessionUpdate, replayMessageID, txt)
		} else if txt != "" && !s.isCompactActive() {
			s.streamMu.Lock()
			s.curText.WriteString(txt)
			s.curStatus = "正在生成回复…"
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    model,
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}
	case "tool_call":
		toolName := chooseNonEmpty(u.Title, chooseNonEmpty(u.Kind, "tool"))
		inStr := strings.TrimSpace(string(u.RawInput))
		if !replaying || s.replayCaptureEnabled() {
			s.upsertACPToolCall(u.ToolCallID, toolName, inStr, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
		}
	case "tool_call_update":
		if replaying && !s.replayCaptureEnabled() {
			return
		}
		if u.ToolCallID != "" {
			terminal := u.Status == "completed" || u.Status == "failed"
			st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
			switch u.Status {
			case "failed":
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
			case "completed":
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			}
			toolName := chooseNonEmpty(u.Title, u.Kind)
			inStr := strings.TrimSpace(string(u.RawInput))
			s.upsertACPToolCall(u.ToolCallID, toolName, inStr, st)

			outTxt := extractACPOutputText(u.RawOutput, u.Content)
			if outTxt != "" {
				shouldEmit := terminal
				if !terminal {
					s.streamMu.Lock()
					if time.Since(s.toolLastEmit[u.ToolCallID]) >= 100*time.Millisecond {
						s.toolLastEmit[u.ToolCallID] = time.Now()
						shouldEmit = true
					}
					s.streamMu.Unlock()
				} else {
					s.streamMu.Lock()
					delete(s.toolLastEmit, u.ToolCallID)
					s.streamMu.Unlock()
				}
				if shouldEmit {
					s.upsertACPToolResult(u.ToolCallID, outTxt, u.Status == "failed")
				}
			}
		}
	case "config_option_update":
		s.applySessionSetupResult(s.currentSessionID(), rawEnv.Update)
	case "usage_update":
		if sub := strings.TrimSpace(string(u.Meta.SubagentContext)); sub != "" && sub != "null" {
			return
		}
		s.applyContextUsageUpdate(u.Used, u.Size)
	}
}

func (s *acpRPCSession) handleServerRequest(msg jsonRPCResponse) {
	reqID := s.nextID("acp-req")
	if msg.Method == "session/request_permission" {
		var p struct {
			ToolCall *struct {
				Title    string          `json:"title"`
				Kind     string          `json:"kind"`
				RawInput json.RawMessage `json:"rawInput"`
			} `json:"toolCall"`
			Options []struct {
				OptionID string `json:"optionId"`
				Name     string `json:"name"`
				Kind     string `json:"kind"`
			} `json:"options"`
		}
		_ = json.Unmarshal(msg.Params, &p)
		optMap := make(map[string]string)
		var uiOpts []*sidekickv1.RuntimeRequestOption
		for _, o := range p.Options {
			kindLow := strings.ToLower(strings.TrimSpace(o.Kind))
			decID := "accept"
			switch kindLow {
			case "allow_always", "allow_session", "accept_for_session":
				decID = "acceptForSession"
			case "allow_once", "allow":
				decID = "accept"
			case "reject_once", "reject_always", "reject", "deny":
				decID = "decline"
			default:
				if strings.Contains(kindLow, "session") || strings.Contains(kindLow, "always") {
					if strings.Contains(kindLow, "reject") || strings.Contains(kindLow, "deny") {
						decID = "decline"
					} else {
						decID = "acceptForSession"
					}
				} else if strings.Contains(kindLow, "reject") || strings.Contains(kindLow, "deny") {
					decID = "decline"
				}
			}
			if _, exists := optMap[decID]; !exists || kindLow == "allow_once" || kindLow == "allow_always" || kindLow == "reject_once" {
				optMap[decID] = o.OptionID
			}
			uiOpts = append(uiOpts, &sidekickv1.RuntimeRequestOption{
				Id:    decID,
				Label: chooseNonEmpty(o.Name, decID),
			})
		}
		title := "请求工具权限"
		toolName := "tool"
		detail := ""
		if p.ToolCall != nil {
			title = chooseNonEmpty(p.ToolCall.Title, title)
			toolName = chooseNonEmpty(p.ToolCall.Kind, toolName)
			detail = strings.TrimSpace(string(p.ToolCall.RawInput))
		}
		autoOptID := ""
		if shouldAutoApproveForMode(s.Config().GetRuntimeMode(), toolName) || s.isToolApprovedForSession(toolName) {
			autoOptID = chooseNonEmpty(optMap["acceptForSession"], optMap["accept"])
		}
		if autoOptID != "" {
			var rawID any
			_ = json.Unmarshal(msg.ID, &rawID)
			_ = s.proc.writeLine(map[string]any{
				"jsonrpc": "2.0",
				"id":      rawID,
				"result":  map[string]any{"outcome": map[string]any{"outcome": "selected", "optionId": autoOptID}},
			})
			return
		}
		s.srvMu.Lock()
		s.srvReqs[reqID] = acpServerReq{rpcID: msg.ID, method: msg.Method, toolName: toolName, options: optMap}
		s.srvMu.Unlock()
		s.openRequest(&sidekickv1.RuntimeRequest{
			RequestId:       reqID,
			Kind:            sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
			Title:           title,
			Detail:          detail,
			ToolName:        toolName,
			ApprovalOptions: uiOpts,
			Dismissible:     true,
		})
		return
	}

	if msg.Method == "elicitation/create" || msg.Method == "session/elicitation" {
		req, form := parseInputForm(reqID, msg.Params)
		if req == nil {
			_ = s.proc.writeLine(map[string]any{"jsonrpc": "2.0", "id": msg.ID, "result": map[string]any{"action": "cancel"}})
			return
		}
		s.srvMu.Lock()
		s.srvReqs[reqID] = acpServerReq{rpcID: msg.ID, method: msg.Method, form: form}
		s.srvMu.Unlock()
		s.openRequest(req)
	}
}
