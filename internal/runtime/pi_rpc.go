package runtime

import (
	"context"
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

//go:embed pi_extension.ts
var piExtensionSource string

type piPendingResp struct {
	ch chan piRPCEnvelope
}

type piModelRecord struct {
	ID               string            `json:"id"`
	Name             string            `json:"name"`
	Provider         string            `json:"provider"`
	Reasoning        bool              `json:"reasoning"`
	ThinkingLevelMap map[string]string `json:"thinkingLevelMap"`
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

	modelsMu   sync.Mutex
	models     []piModelRecord
	baseLevels []string

	// Staged config when changed while agent is actively executing a turn.
	stagedMu       sync.Mutex
	stagedModel    string
	stagedThinking string
	stagedMode     sidekickv1.RuntimeMode

	// Pending interactive extension UI requests waiting for RespondRequest.
	uiMu     sync.Mutex
	uiMethod map[string]string
	uiTool   map[string]string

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

func startPiRPC(ctx context.Context, spec StartSpec) (*piRPCSession, error) {
	extPath, err := materializePiExtension(spec.StateDir)
	if err != nil {
		return nil, fmt.Errorf("pi materialize extension: %w", err)
	}

	args := []string{"--mode", "rpc", "--extension", extPath}
	if spec.ResumePath != "" {
		args = append(args, "--session", spec.ResumePath)
	} else if spec.ResumeConvID != "" {
		args = append(args, "--session", spec.ResumeConvID)
	}

	initialMode := spec.DefaultRuntimeMode
	if initialMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		initialMode = sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS
	}

	extraEnv := map[string]string{
		"SIDEKICK_RUNTIME_MODE": runtimeModeToString(initialMode),
	}
	proc, err := startStdioProc(ctx, spec, "pi", args, extraEnv)
	if err != nil {
		return nil, err
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s := &piRPCSession{
		sessionBase:   newSessionBase(spec, initialMode),
		proc:          proc,
		cancel:        cancel,
		pending:       make(map[string]*piPendingResp),
		baseLevels:    []string{"off", "minimal", "low", "medium", "high"},
		uiMethod:      make(map[string]string),
		uiTool:        make(map[string]string),
		toolCallSeq:   make(map[string]uint64),
		toolResultSeq: make(map[string]uint64),
		toolMeta:      make(map[string]piToolMeta),
		toolLastEmit:  make(map[string]time.Time),
	}
	s.cfg.SupportsSteer = true
	s.cfg.SupportsMidTurnConfig = false

	go func() {
		proc.readLines(runCtx, s.handleLine)
		s.failPendingRPCs()
		s.markClosed("pi rpc exited")
	}()

	// Initial handshake: query active state, available models, and thinking levels.
	initCtx, initCancel := context.WithTimeout(ctx, 10*time.Second)
	defer initCancel()
	_ = s.refreshDiscovery(initCtx)
	return s, nil
}

func (s *piRPCSession) Close() error {
	s.cancel()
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
			s.baseLevels = ld.Levels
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
		lvls := computePiModelLevels(baseLevels, m)
		isCur := (st.Model != nil && m.ID == st.Model.ID && m.Provider == st.Model.Provider) || slug == curSlug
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
		activeModelLevels = computePiModelLevels(baseLevels, *st.Model)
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
	s.cfg.IsRunning = st.IsStreaming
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

func computePiModelLevels(base []string, m piModelRecord) []string {
	if !m.Reasoning {
		return []string{"off"}
	}
	out := make([]string, 0, len(base)+2)
	seen := make(map[string]bool)
	for _, l := range base {
		if l != "" && !seen[l] {
			out = append(out, l)
			seen[l] = true
		}
	}
	for _, extra := range []string{"xhigh", "max"} {
		if _, ok := m.ThinkingLevelMap[extra]; ok && !seen[extra] {
			out = append(out, extra)
			seen[extra] = true
		}
	}
	if len(out) == 0 {
		return defaultThinkingLevels()[:5]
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
	}
	if nextThinking != "" {
		s.cfg.ThinkingLevel = nextThinking
	}
	if nextMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		s.cfg.RuntimeMode = nextMode
	}
	s.emitConfigLocked()
	s.mu.Unlock()

	if running {
		// Stage model/thinking for the next SendPrompt without interrupting an active turn.
		s.stagedMu.Lock()
		if modelChanged {
			s.stagedModel = nextModel
		}
		if thinkingChanged || modelChanged {
			if nextThinking != "" {
				s.stagedThinking = nextThinking
			} else if s.stagedThinking == "" {
				s.stagedThinking = curThinking
			}
		}
		if modeChanged {
			s.stagedMode = nextMode
		}
		s.stagedMu.Unlock()
		return s.Config(), nil
	}

	if err := s.applyConfigLive(ctx, modelChanged, nextModel, thinkingChanged || modelChanged, chooseNonEmpty(nextThinking, curThinking), modeChanged, nextMode); err != nil {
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
	if applyModel && model != "" {
		if prov, mid, ok := s.resolvePiModel(model); ok && prov != "" && mid != "" {
			if _, err := s.callRPC(ctx, map[string]any{
				"type":     "set_model",
				"provider": prov,
				"modelId":  mid,
			}); err != nil {
				return err
			}
		}
	}
	if applyThinking && thinking != "" {
		if _, err := s.callRPC(ctx, map[string]any{
			"type":  "set_thinking_level",
			"level": thinking,
		}); err != nil {
			return err
		}
	}
	if applyMode && mode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		// Ignore response errors if custom command isn't active in tests.
		_ = s.proc.writeLine(map[string]any{
			"type":              "prompt",
			"message":           "/sidekick-mode " + runtimeModeToString(mode),
			"streamingBehavior": "steer",
		})
	}
	return nil
}

func (s *piRPCSession) SendPrompt(ctx context.Context, text string) error {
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

	if trimmed == "/compact" || strings.HasPrefix(trimmed, "/compact ") {
		instructions := strings.TrimSpace(strings.TrimPrefix(trimmed, "/compact"))
		cmd := map[string]any{"type": "compact"}
		if instructions != "" {
			cmd["customInstructions"] = instructions
		}
		return s.proc.writeLine(cmd)
	}

	s.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
	})
	s.setRunning(true)
	model := ""
	if cfg := s.Config(); cfg != nil {
		model = cfg.Model
	}
	s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
		Active: true,
		Model:  model,
		Status: "思考中…",
	})
	return s.proc.writeLine(map[string]any{
		"type":              "prompt",
		"message":           trimmed,
		"streamingBehavior": "steer",
	})
}

func (s *piRPCSession) Interrupt(_ context.Context) error {
	_ = s.proc.writeLine(map[string]any{"type": "clear_queue"})
	return s.proc.writeLine(map[string]any{"type": "abort"})
}

func (s *piRPCSession) RespondRequest(_ context.Context, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.RequestId) == "" {
		return errors.New("missing request_id")
	}
	s.uiMu.Lock()
	method := s.uiMethod[req.RequestId]
	toolName := s.uiTool[req.RequestId]
	delete(s.uiMethod, req.RequestId)
	delete(s.uiTool, req.RequestId)
	s.uiMu.Unlock()

	if req.Cancelled {
		s.resolveRequest(req.RequestId)
		return s.proc.writeLine(map[string]any{
			"type":      "extension_ui_response",
			"id":        req.RequestId,
			"cancelled": true,
		})
	}

	switch method {
	case "confirm":
		dec := strings.ToLower(strings.TrimSpace(req.Decision))
		confirmed := dec == "accept" || dec == "acceptforsession" || dec == "allow" || dec == "yes"
		if dec == "acceptforsession" && toolName != "" {
			s.markToolApprovedForSession(toolName)
		}
		s.resolveRequest(req.RequestId)
		return s.proc.writeLine(map[string]any{
			"type":      "extension_ui_response",
			"id":        req.RequestId,
			"confirmed": confirmed,
		})
	default:
		val := strings.TrimSpace(req.Feedback)
		if val == "" && len(req.Answers) > 0 {
			a := req.Answers[0]
			if strings.TrimSpace(a.CustomText) != "" {
				val = strings.TrimSpace(a.CustomText)
			} else if len(a.SelectedValues) > 0 {
				val = strings.Join(a.SelectedValues, ", ")
			}
		}
		s.resolveRequest(req.RequestId)
		return s.proc.writeLine(map[string]any{
			"type":  "extension_ui_response",
			"id":    req.RequestId,
			"value": val,
		})
	}
}

func (s *piRPCSession) handleLine(raw []byte) {
	var env piRPCEnvelope
	if json.Unmarshal(raw, &env) != nil {
		return
	}

	if env.Type == "response" && env.ID != "" {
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

	switch env.Type {
	case "agent_start":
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
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: true, Model: m, Status: "思考中…"})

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
		s.updateDraftCoalesced(draft)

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
				Model:    chooseNonEmpty(s.curModel, s.Config().GetModel()),
			}
			s.streamMu.Unlock()

			st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			if env.IsError {
				st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
			}
			s.upsertPiToolCall(env.ToolCallID, env.ToolName, "", st)
			s.upsertPiToolResult(env.ToolCallID, outStr, env.IsError)
			s.updateDraftCoalesced(draft)
		}

	case "extension_ui_request":
		s.handleExtensionUIRequest(env)

	case "agent_settled", "agent_end":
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
		s.updateMessage(seq, sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part)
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
		s.updateMessage(seq, sidekickv1.Role_ROLE_TOOL, callID+"-res", "", part)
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
		Model:    chooseNonEmpty(s.curModel, s.Config().GetModel()),
	}
	s.streamMu.Unlock()

	if pendingCallID != "" {
		s.upsertPiToolCall(pendingCallID, pendingToolName, pendingArgs, pendingStatus)
	}
	s.updateDraftCoalesced(draft)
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
		} `json:"message"`
	}
	if json.Unmarshal(raw, &msgEnv) != nil || msgEnv.Message.Role != "assistant" {
		return
	}
	parts := parsePiContentParts(msgEnv.Message.Content)
	model := chooseNonEmpty(msgEnv.Message.Model, s.Config().GetModel())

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
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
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

func (s *piRPCSession) handleExtensionUIRequest(env piRPCEnvelope) {
	switch env.Method {
	case "notify", "setStatus", "setWidget", "setTitle", "set_editor_text":
		return
	}

	msgText, _ := env.RawMessage.(string)
	if env.Method == "confirm" {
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

	if env.Method == "select" || env.Method == "input" || env.Method == "editor" {
		s.uiMu.Lock()
		s.uiMethod[env.ID] = env.Method
		s.uiMu.Unlock()

		var opts []*sidekickv1.RuntimeRequestOption
		for _, o := range env.Options {
			opts = append(opts, &sidekickv1.RuntimeRequestOption{
				Id:    o,
				Label: o,
			})
		}
		questionText := chooseNonEmpty(env.Title, chooseNonEmpty(msgText, "请输入回答"))
		if env.Prefill != "" {
			questionText = questionText + "\n" + env.Prefill
		}
		s.openRequest(&sidekickv1.RuntimeRequest{
			RequestId:   env.ID,
			Kind:        sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT,
			Title:       chooseNonEmpty(env.Title, "等待你的选择"),
			Dismissible: true,
			Questions: []*sidekickv1.RuntimeQuestion{
				{
					Id:                env.ID,
					Header:            "选择",
					Question:          questionText,
					Options:           opts,
					MultiSelect:       false,
					AllowCustomAnswer: env.Method != "select" || len(opts) == 0,
				},
			},
		})
	}
}

func extractToolFromConfirmTitle(title string) string {
	t := strings.TrimSpace(title)
	t = strings.TrimPrefix(t, "允许执行 ")
	t = strings.TrimPrefix(t, "Allow ")
	t = strings.TrimSuffix(t, "？")
	t = strings.TrimSuffix(t, "?")
	return strings.TrimSpace(t)
}
