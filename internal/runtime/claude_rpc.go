package runtime

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type claudeCtrlPending struct {
	ch chan json.RawMessage
}

type claudeCtrlReq struct {
	reqID    string
	toolName string
	input    json.RawMessage
}

type claudeToolMeta struct {
	name     string
	inputBuf strings.Builder
	inputStr string
	done     bool
	failed   bool
	lastEmit time.Time
}

type claudeRPCSession struct {
	*sessionBase
	proc   *stdioProc
	cancel context.CancelFunc

	ctrlMu      sync.Mutex
	ctrlPending map[string]*claudeCtrlPending

	permMu   sync.Mutex
	permReqs map[string]claudeCtrlReq

	streamMu    sync.Mutex
	curModel    string
	curThinking strings.Builder
	curText     strings.Builder
	curStatus   string
	blockToolID map[int]string
	toolCallSeq map[string]uint64
	toolMeta    map[string]*claudeToolMeta
}

func startClaudeRPC(ctx context.Context, spec StartSpec) (*claudeRPCSession, error) {
	args := []string{
		"--print",
		"--verbose",
		"--input-format", "stream-json",
		"--output-format", "stream-json",
		"--include-partial-messages",
		"--permission-prompts", "host",
	}
	if spec.ResumeConvID != "" {
		args = append(args, "--resume", spec.ResumeConvID)
	}

	proc, err := startStdioProc(ctx, spec, "claude", args, nil)
	if err != nil {
		return nil, err
	}

	initialMode := spec.DefaultRuntimeMode
	if initialMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		initialMode = sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s := &claudeRPCSession{
		sessionBase: newSessionBase(spec, initialMode),
		proc:        proc,
		cancel:      cancel,
		ctrlPending: make(map[string]*claudeCtrlPending),
		permReqs:    make(map[string]claudeCtrlReq),
		blockToolID: make(map[int]string),
		toolCallSeq: make(map[string]uint64),
		toolMeta:    make(map[string]*claudeToolMeta),
	}
	s.cfg.SupportsSteer = true
	s.cfg.SupportsMidTurnConfig = true
	s.cfg.AvailableThinkingLevels = []string{"off", "low", "medium", "high"}
	s.cfg.ThinkingLevel = "high"

	go func() {
		proc.readLines(runCtx, s.handleLine)
		s.failCtrl()
		s.markClosed("claude stream exited")
	}()

	initCtx, initCancel := context.WithTimeout(ctx, 10*time.Second)
	defer initCancel()
	if resp, err := s.sendControl(initCtx, map[string]any{"subtype": "initialize"}); err == nil {
		s.applyInitializeResponse(resp)
	}
	if initialMode != sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED {
		_, _ = s.sendControl(initCtx, map[string]any{
			"subtype": "set_permission_mode",
			"mode":    mapClaudePermissionMode(initialMode),
		})
	}
	return s, nil
}

func (s *claudeRPCSession) Close() error {
	s.cancel()
	err := s.proc.close()
	s.markClosed("session stopped")
	return err
}

func (s *claudeRPCSession) sendControl(ctx context.Context, body map[string]any) (json.RawMessage, error) {
	reqID := s.nextID("claude-ctrl")
	waiter := &claudeCtrlPending{ch: make(chan json.RawMessage, 1)}
	s.ctrlMu.Lock()
	s.ctrlPending[reqID] = waiter
	s.ctrlMu.Unlock()

	if err := s.proc.writeLine(map[string]any{
		"type":       "control_request",
		"request_id": reqID,
		"request":    body,
	}); err != nil {
		s.ctrlMu.Lock()
		delete(s.ctrlPending, reqID)
		s.ctrlMu.Unlock()
		return nil, err
	}

	select {
	case raw, ok := <-waiter.ch:
		if !ok {
			return nil, errors.New("claude control channel closed")
		}
		return raw, nil
	case <-ctx.Done():
		s.ctrlMu.Lock()
		delete(s.ctrlPending, reqID)
		s.ctrlMu.Unlock()
		return nil, ctx.Err()
	}
}

func (s *claudeRPCSession) failCtrl() {
	s.ctrlMu.Lock()
	for k, w := range s.ctrlPending {
		close(w.ch)
		delete(s.ctrlPending, k)
	}
	s.ctrlMu.Unlock()
}

func (s *claudeRPCSession) applyInitializeResponse(raw json.RawMessage) {
	var env struct {
		Response struct {
			Subtype  string `json:"subtype"`
			Response struct {
				Models []struct {
					Value                 string   `json:"value"`
					DisplayName           string   `json:"displayName"`
					SupportsEffort        *bool    `json:"supportsEffort"`
					SupportedEffortLevels []string `json:"supportedEffortLevels"`
				} `json:"models"`
			} `json:"response"`
		} `json:"response"`
	}
	if json.Unmarshal(raw, &env) != nil {
		return
	}
	var opts []*sidekickv1.ModelOption
	defaultLvls := []string{"off", "low", "medium", "high"}
	var activeLevels []string
	for i, m := range env.Response.Response.Models {
		if m.Value == "" {
			continue
		}
		reasoning := true
		lvls := defaultLvls
		if len(m.SupportedEffortLevels) > 0 {
			lvls = []string{"off"}
			seen := map[string]bool{"off": true}
			for _, lvl := range m.SupportedEffortLevels {
				if lvl != "" && !seen[lvl] {
					lvls = append(lvls, lvl)
					seen[lvl] = true
				}
			}
		} else if m.SupportsEffort != nil && !*m.SupportsEffort {
			reasoning = false
			lvls = []string{"off"}
		}
		if i == 0 {
			activeLevels = lvls
		}
		opts = append(opts, &sidekickv1.ModelOption{
			Id:             m.Value,
			Provider:       "anthropic",
			Name:           chooseNonEmpty(m.DisplayName, m.Value),
			Reasoning:      reasoning,
			ThinkingLevels: lvls,
			Current:        i == 0,
		})
	}
	if len(opts) == 0 {
		opts = []*sidekickv1.ModelOption{
			{Id: "claude-sonnet-4-5", Provider: "anthropic", Name: "Claude Sonnet", Reasoning: true, ThinkingLevels: defaultLvls, Current: true},
			{Id: "claude-opus-4-1", Provider: "anthropic", Name: "Claude Opus", Reasoning: true, ThinkingLevels: defaultLvls},
		}
		activeLevels = defaultLvls
	}
	s.mu.Lock()
	if s.cfg.Model == "" && len(opts) > 0 {
		s.cfg.Model = opts[0].Id
	}
	if len(activeLevels) > 0 {
		s.cfg.AvailableThinkingLevels = append([]string(nil), activeLevels...)
	}
	s.cfg.AvailableModels = opts
	s.emitConfigLocked()
	s.mu.Unlock()
}

func (s *claudeRPCSession) SetConfig(ctx context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	if req == nil {
		return s.Config(), nil
	}
	s.mu.Lock()
	nextModel := strings.TrimSpace(req.Model)
	nextThinking := strings.TrimSpace(req.ThinkingLevel)
	nextMode := req.RuntimeMode
	modelChanged := nextModel != "" && nextModel != s.cfg.Model
	thinkingChanged := nextThinking != "" && nextThinking != s.cfg.ThinkingLevel
	modeChanged := nextMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED && nextMode != s.cfg.RuntimeMode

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
	if modeChanged {
		s.cfg.RuntimeMode = nextMode
	}
	s.emitConfigLocked()
	s.mu.Unlock()

	if modelChanged {
		_, _ = s.sendControl(ctx, map[string]any{
			"subtype": "set_model",
			"model":   nextModel,
		})
	}
	if thinkingChanged {
		_, _ = s.sendControl(ctx, map[string]any{
			"subtype": "apply_flag_settings",
			"settings": map[string]any{
				"effortLevel":           nextThinking,
				"alwaysThinkingEnabled": nextThinking != "off",
			},
		})
	}
	if modeChanged {
		_, _ = s.sendControl(ctx, map[string]any{
			"subtype": "set_permission_mode",
			"mode":    mapClaudePermissionMode(nextMode),
		})
	}
	return s.Config(), nil
}

func (s *claudeRPCSession) SendPrompt(_ context.Context, text string) error {
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return nil
	}
	wasRunning := s.Config().GetIsRunning()
	s.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
	})
	model := s.Config().GetModel()
	if wasRunning {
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
		s.updateDraftCoalesced(draft)
	} else {
		s.setRunning(true)
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active: true,
			Model:  model,
			Status: "思考中…",
		})
	}
	return s.proc.writeLine(map[string]any{
		"type": "user",
		"message": map[string]any{
			"role":    "user",
			"content": trimmed,
		},
	})
}

func (s *claudeRPCSession) Interrupt(ctx context.Context) error {
	_, err := s.sendControl(ctx, map[string]any{"subtype": "interrupt"})
	return err
}

func (s *claudeRPCSession) RespondRequest(_ context.Context, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.RequestId) == "" {
		return errors.New("missing request_id")
	}
	s.permMu.Lock()
	pr, ok := s.permReqs[req.RequestId]
	delete(s.permReqs, req.RequestId)
	s.permMu.Unlock()
	if !ok {
		return fmt.Errorf("request %s not found", req.RequestId)
	}

	var respPayload map[string]any
	if strings.EqualFold(pr.toolName, "AskUserQuestion") {
		if req.Cancelled {
			respPayload = map[string]any{"behavior": "deny", "message": "User cancelled question"}
		} else {
			var orig map[string]any
			_ = json.Unmarshal(pr.input, &orig)
			if orig == nil {
				orig = map[string]any{}
			}
			ansMap := make(map[string]string)
			for _, a := range req.Answers {
				v := strings.TrimSpace(a.CustomText)
				if v == "" && len(a.SelectedValues) > 0 {
					v = strings.Join(a.SelectedValues, ", ")
				}
				ansMap[a.QuestionId] = v
			}
			if len(ansMap) == 0 && strings.TrimSpace(req.Feedback) != "" {
				var qi struct {
					Questions []struct {
						Question string `json:"question"`
					} `json:"questions"`
				}
				_ = json.Unmarshal(pr.input, &qi)
				qid := "q1"
				if len(qi.Questions) > 0 && strings.TrimSpace(qi.Questions[0].Question) != "" {
					qid = qi.Questions[0].Question
				}
				ansMap[qid] = strings.TrimSpace(req.Feedback)
			}
			orig["answers"] = ansMap
			respPayload = map[string]any{"behavior": "allow", "updatedInput": orig}
		}
	} else {
		dec := strings.ToLower(strings.TrimSpace(req.Decision))
		if !req.Cancelled && (dec == "accept" || dec == "acceptforsession" || dec == "allow" || dec == "yes") {
			if dec == "acceptforsession" {
				s.markToolApprovedForSession(pr.toolName)
			}
			var orig any
			_ = json.Unmarshal(pr.input, &orig)
			respPayload = map[string]any{"behavior": "allow", "updatedInput": orig}
		} else {
			msg := chooseNonEmpty(req.Feedback, "Denied by user")
			respPayload = map[string]any{"behavior": "deny", "message": msg}
		}
	}

	s.resolveRequest(req.RequestId)
	return s.proc.writeLine(map[string]any{
		"type": "control_response",
		"response": map[string]any{
			"subtype":    "success",
			"request_id": pr.reqID,
			"response":   respPayload,
		},
	})
}

func (s *claudeRPCSession) upsertClaudeToolCall(callID, name, inputJSON string, status sidekickv1.ToolCallStatus) {
	if callID == "" {
		return
	}
	s.streamMu.Lock()
	seq := s.toolCallSeq[callID]
	meta := s.toolMeta[callID]
	if meta == nil {
		meta = &claudeToolMeta{}
		s.toolMeta[callID] = meta
	}
	if strings.TrimSpace(name) != "" {
		meta.name = strings.TrimSpace(name)
	}
	if strings.TrimSpace(inputJSON) != "" && strings.TrimSpace(inputJSON) != "null" {
		meta.inputStr = strings.TrimSpace(inputJSON)
	}
	effName := chooseNonEmpty(meta.name, "tool")
	effInput := chooseNonEmpty(meta.inputStr, "{}")
	model := chooseNonEmpty(s.curModel, s.Config().GetModel())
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
	if msg := s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, callID+"-call", model, part); msg != nil {
		s.streamMu.Lock()
		s.toolCallSeq[callID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *claudeRPCSession) handleLine(raw []byte) {
	var header struct {
		Type      string          `json:"type"`
		Subtype   string          `json:"subtype"`
		SessionID string          `json:"session_id"`
		Model     string          `json:"model"`
		UUID      string          `json:"uuid"`
		RequestID string          `json:"request_id"`
		IsError   bool            `json:"is_error"`
		Result    string          `json:"result"`
		Event     json.RawMessage `json:"event"`
		Request   json.RawMessage `json:"request"`
		Message   *struct {
			Role    string          `json:"role"`
			Model   string          `json:"model"`
			Content json.RawMessage `json:"content"`
		} `json:"message"`
		Response *struct {
			RequestID string `json:"request_id"`
		} `json:"response"`
	}
	if json.Unmarshal(raw, &header) != nil {
		return
	}

	if header.SessionID != "" {
		s.setConversationID(header.SessionID)
	}

	switch header.Type {
	case "system":
		if header.Model != "" {
			s.mu.Lock()
			s.cfg.Model = header.Model
			s.emitConfigLocked()
			s.mu.Unlock()
		}

	case "control_response":
		if header.Response != nil && header.Response.RequestID != "" {
			s.ctrlMu.Lock()
			w, ok := s.ctrlPending[header.Response.RequestID]
			if ok {
				delete(s.ctrlPending, header.Response.RequestID)
			}
			s.ctrlMu.Unlock()
			if ok {
				w.ch <- raw
			}
		}

	case "control_request":
		s.handleControlRequest(header.RequestID, header.Request)

	case "stream_event":
		s.handleStreamEvent(header.Event)

	case "assistant":
		if header.Message == nil {
			return
		}
		parts := parseClaudeBlockParts(header.Message.Content)
		if len(parts) == 0 {
			return
		}
		model := chooseNonEmpty(header.Message.Model, s.Config().GetModel())
		var nonToolParts []*sidekickv1.Part
		var toolParts []*sidekickv1.ToolCallPart
		for _, p := range parts {
			if tc := p.GetToolCall(); tc != nil {
				toolParts = append(toolParts, tc)
			} else {
				nonToolParts = append(nonToolParts, p)
			}
		}
		if len(nonToolParts) > 0 {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, header.UUID, model, nonToolParts...)
		}
		for _, tc := range toolParts {
			s.streamMu.Lock()
			meta := s.toolMeta[tc.CallId]
			done := meta != nil && meta.done
			failed := meta != nil && meta.failed
			s.streamMu.Unlock()
			st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
			if done {
				if failed {
					st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
				} else {
					st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
				}
			}
			s.upsertClaudeToolCall(tc.CallId, tc.Name, tc.InputJson, st)
		}
		s.streamMu.Lock()
		s.curThinking.Reset()
		s.curText.Reset()
		clear(s.blockToolID)
		curStatus := s.curStatus
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
			Active: len(toolParts) > 0,
			Model:  model,
			Status: curStatus,
		})

	case "user":
		if header.Message == nil {
			return
		}
		parts := parseClaudeBlockParts(header.Message.Content)
		if len(parts) == 0 {
			return
		}
		// Classify tool_result-only user frames as ROLE_TOOL so multi-step turns merge.
		allTools := true
		for _, p := range parts {
			if p.GetToolResult() == nil {
				allTools = false
				break
			}
		}
		if allTools {
			for _, p := range parts {
				if tr := p.GetToolResult(); tr != nil && tr.CallId != "" {
					st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
					if tr.IsError {
						st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
					}
					s.streamMu.Lock()
					meta := s.toolMeta[tr.CallId]
					if meta == nil {
						meta = &claudeToolMeta{}
						s.toolMeta[tr.CallId] = meta
					}
					meta.done = true
					meta.failed = tr.IsError
					s.streamMu.Unlock()
					s.upsertClaudeToolCall(tr.CallId, "", "", st)
				}
			}
			s.appendMessage(sidekickv1.Role_ROLE_TOOL, header.UUID, "", parts...)
			s.streamMu.Lock()
			s.curStatus = "思考中…"
			draft := &sidekickv1.StreamingDraft{
				Active: true,
				Status: s.curStatus,
				Model:  chooseNonEmpty(s.curModel, s.Config().GetModel()),
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}

	case "result":
		if header.IsError && strings.TrimSpace(header.Result) != "" {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, header.UUID, s.Config().GetModel(), &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "⚠️ " + strings.TrimSpace(header.Result)}},
			})
		}
		s.streamMu.Lock()
		s.curThinking.Reset()
		s.curText.Reset()
		s.curStatus = ""
		clear(s.blockToolID)
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: s.Config().GetModel()})
		s.flushDraftNow()
		s.setRunning(false)
	}
}

func (s *claudeRPCSession) handleStreamEvent(raw json.RawMessage) {
	if len(raw) == 0 {
		return
	}
	var ev struct {
		Type         string `json:"type"`
		Index        int    `json:"index"`
		ContentBlock *struct {
			Type string `json:"type"`
			ID   string `json:"id"`
			Name string `json:"name"`
		} `json:"content_block"`
		Delta *struct {
			Type        string `json:"type"`
			Text        string `json:"text"`
			Thinking    string `json:"thinking"`
			PartialJSON string `json:"partial_json"`
		} `json:"delta"`
		Message *struct {
			Model string `json:"model"`
		} `json:"message"`
	}
	if json.Unmarshal(raw, &ev) != nil {
		return
	}

	var toolCallID, toolName, toolInput string
	shouldUpsertTool := false

	s.streamMu.Lock()
	switch ev.Type {
	case "message_start":
		s.curThinking.Reset()
		s.curText.Reset()
		clear(s.blockToolID)
		if ev.Message != nil && ev.Message.Model != "" {
			s.curModel = ev.Message.Model
		}
		s.curStatus = "思考中…"
	case "content_block_start":
		if ev.ContentBlock != nil && ev.ContentBlock.Type == "tool_use" && ev.ContentBlock.Name != "" {
			s.curStatus = "正在执行 " + ev.ContentBlock.Name + "…"
			if ev.ContentBlock.ID != "" {
				s.blockToolID[ev.Index] = ev.ContentBlock.ID
				s.toolMeta[ev.ContentBlock.ID] = &claudeToolMeta{name: ev.ContentBlock.Name}
				toolCallID = ev.ContentBlock.ID
				toolName = ev.ContentBlock.Name
				toolInput = "{}"
				shouldUpsertTool = true
			}
		}
	case "content_block_delta":
		if ev.Delta != nil {
			switch ev.Delta.Type {
			case "thinking_delta":
				s.curThinking.WriteString(ev.Delta.Thinking)
				s.curStatus = "思考中…"
			case "text_delta":
				s.curText.WriteString(ev.Delta.Text)
				s.curStatus = "正在生成回复…"
			case "input_json_delta":
				cid := s.blockToolID[ev.Index]
				if cid != "" && ev.Delta.PartialJSON != "" {
					meta := s.toolMeta[cid]
					if meta != nil {
						meta.inputBuf.WriteString(ev.Delta.PartialJSON)
						if time.Since(meta.lastEmit) >= 120*time.Millisecond {
							meta.lastEmit = time.Now()
							toolCallID = cid
							toolName = meta.name
							toolInput = meta.inputBuf.String()
							shouldUpsertTool = true
						}
					}
				}
				s.streamMu.Unlock()
				if shouldUpsertTool {
					s.upsertClaudeToolCall(toolCallID, toolName, toolInput, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
				}
				return
			default:
				s.streamMu.Unlock()
				return
			}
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

	if shouldUpsertTool {
		s.upsertClaudeToolCall(toolCallID, toolName, toolInput, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
	}
	s.updateDraftCoalesced(draft)
}

func (s *claudeRPCSession) handleControlRequest(ctrlID string, raw json.RawMessage) {
	var body struct {
		Subtype  string          `json:"subtype"`
		ToolName string          `json:"tool_name"`
		Input    json.RawMessage `json:"input"`
	}
	if json.Unmarshal(raw, &body) != nil || body.Subtype != "can_use_tool" {
		return
	}

	if strings.EqualFold(body.ToolName, "AskUserQuestion") {
		var qi struct {
			Questions []struct {
				Header      string `json:"header"`
				Question    string `json:"question"`
				MultiSelect bool   `json:"multiSelect"`
				Options     []struct {
					Label       string `json:"label"`
					Description string `json:"description"`
				} `json:"options"`
			} `json:"questions"`
		}
		_ = json.Unmarshal(body.Input, &qi)
		reqID := chooseNonEmpty(ctrlID, s.nextID("ask"))
		s.permMu.Lock()
		s.permReqs[reqID] = claudeCtrlReq{reqID: ctrlID, toolName: body.ToolName, input: body.Input}
		s.permMu.Unlock()

		var qs []*sidekickv1.RuntimeQuestion
		for i, q := range qi.Questions {
			var opts []*sidekickv1.RuntimeRequestOption
			for _, o := range q.Options {
				opts = append(opts, &sidekickv1.RuntimeRequestOption{
					Id:          o.Label,
					Label:       o.Label,
					Description: o.Description,
				})
			}
			qs = append(qs, &sidekickv1.RuntimeQuestion{
				Id:                chooseNonEmpty(q.Question, fmt.Sprintf("q%d", i+1)),
				Header:            q.Header,
				Question:          q.Question,
				Options:           opts,
				MultiSelect:       q.MultiSelect,
				AllowCustomAnswer: true,
			})
		}
		s.openRequest(&sidekickv1.RuntimeRequest{
			RequestId:   reqID,
			Kind:        sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT,
			Title:       "等待你的选择",
			Dismissible: true,
			Questions:   qs,
		})
		return
	}

	mode := s.Config().GetRuntimeMode()
	if shouldAutoApproveForMode(mode, body.ToolName) || s.isToolApprovedForSession(body.ToolName) {
		var orig any
		_ = json.Unmarshal(body.Input, &orig)
		_ = s.proc.writeLine(map[string]any{
			"type": "control_response",
			"response": map[string]any{
				"subtype":    "success",
				"request_id": ctrlID,
				"response":   map[string]any{"behavior": "allow", "updatedInput": orig},
			},
		})
		return
	}

	reqID := chooseNonEmpty(ctrlID, s.nextID("perm"))
	s.permMu.Lock()
	s.permReqs[reqID] = claudeCtrlReq{reqID: ctrlID, toolName: body.ToolName, input: body.Input}
	s.permMu.Unlock()

	s.openRequest(&sidekickv1.RuntimeRequest{
		RequestId: reqID,
		Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
		Title:     fmt.Sprintf("允许执行 %s？", body.ToolName),
		Detail:    strings.TrimSpace(string(body.Input)),
		ToolName:  body.ToolName,
		ApprovalOptions: []*sidekickv1.RuntimeRequestOption{
			{Id: "accept", Label: "允许一次"},
			{Id: "acceptForSession", Label: "本会话允许"},
			{Id: "decline", Label: "拒绝"},
		},
		Dismissible: true,
	})
}

func parseClaudeBlockParts(raw json.RawMessage) []*sidekickv1.Part {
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
		Input     json.RawMessage `json:"input"`
		ToolUseID string          `json:"tool_use_id"`
		Content   json.RawMessage `json:"content"`
		IsError   bool            `json:"is_error"`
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
		case "tool_use":
			inStr := strings.TrimSpace(string(b.Input))
			if inStr == "" {
				inStr = "{}"
			}
			out = append(out, &sidekickv1.Part{Kind: &sidekickv1.Part_ToolCall{
				ToolCall: &sidekickv1.ToolCallPart{
					CallId:    b.ID,
					Name:      b.Name,
					InputJson: inStr,
					Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
				},
			}})
		case "tool_result":
			resStr := ""
			if json.Unmarshal(b.Content, &resStr) != nil {
				resStr = strings.TrimSpace(string(b.Content))
			}
			out = append(out, &sidekickv1.Part{Kind: &sidekickv1.Part_ToolResult{
				ToolResult: &sidekickv1.ToolResultPart{
					CallId:  b.ToolUseID,
					Output:  resStr,
					IsError: b.IsError,
				},
			}})
		}
	}
	return out
}
