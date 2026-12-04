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

type jsonRPCResponse struct {
	ID     json.RawMessage `json:"id"`
	Method string          `json:"method"`
	Params json.RawMessage `json:"params"`
	Result json.RawMessage `json:"result"`
	Error  *struct {
		Code    int    `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

type codexPendingCall struct {
	ch chan jsonRPCResponse
}

type codexServerReq struct {
	rpcID       json.RawMessage
	method      string
	tool        string
	questionIDs []string
}

type codexToolMeta struct {
	name  string
	input string
}

type codexRPCSession struct {
	*sessionBase
	proc   *stdioProc
	cancel context.CancelFunc

	rpcSeq  atomic.Int64
	rpcMu   sync.Mutex
	pending map[string]*codexPendingCall

	threadID string
	turnMu   sync.Mutex
	turnID   string

	srvReqMu sync.Mutex
	srvReqs  map[string]codexServerReq

	streamMu      sync.Mutex
	curThinking   strings.Builder
	curText       strings.Builder
	curStatus     string
	lastTurnErr   string
	itemCallSeq   map[string]uint64
	itemResultSeq map[string]uint64
	itemMeta      map[string]codexToolMeta
	itemLiveOut   map[string]*strings.Builder
	itemLastEmit  map[string]time.Time
}

func startCodexRPC(ctx context.Context, spec StartSpec) (*codexRPCSession, error) {
	proc, err := startStdioProc(ctx, spec, "codex", []string{"app-server"}, nil)
	if err != nil {
		return nil, err
	}

	initialMode := spec.DefaultRuntimeMode
	if initialMode == sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		initialMode = sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED
	}

	runCtx, cancel := context.WithCancel(context.Background())
	s := &codexRPCSession{
		sessionBase:   newSessionBase(spec, initialMode),
		proc:          proc,
		cancel:        cancel,
		pending:       make(map[string]*codexPendingCall),
		srvReqs:       make(map[string]codexServerReq),
		itemCallSeq:   make(map[string]uint64),
		itemResultSeq: make(map[string]uint64),
		itemMeta:      make(map[string]codexToolMeta),
		itemLiveOut:   make(map[string]*strings.Builder),
		itemLastEmit:  make(map[string]time.Time),
	}
	s.cfg.SupportsSteer = true
	s.cfg.SupportsMidTurnConfig = false

	go func() {
		proc.readLines(runCtx, s.handleLine)
		s.failPending()
		s.markClosed("codex app-server exited")
	}()

	initCtx, initCancel := context.WithTimeout(ctx, 12*time.Second)
	defer initCancel()
	if _, err := s.call(initCtx, "initialize", map[string]any{
		"clientInfo": map[string]any{"name": "sidekick", "version": "0.1.0"},
	}); err != nil {
		_ = s.Close()
		return nil, fmt.Errorf("codex initialize: %w", err)
	}
	_ = s.proc.writeLine(map[string]any{
		"jsonrpc": "2.0",
		"method":  "initialized",
		"params":  map[string]any{},
	})

	s.loadModels(initCtx)

	if spec.ResumeConvID != "" {
		res, err := s.call(initCtx, "thread/resume", map[string]any{"threadId": spec.ResumeConvID})
		if err != nil {
			_ = s.Close()
			return nil, fmt.Errorf("codex thread/resume %q: %w", spec.ResumeConvID, err)
		}
		s.applyThreadResponse(res.Result)
		if s.threadID == "" {
			_ = s.Close()
			return nil, fmt.Errorf("codex thread/resume %q: response missing thread id", spec.ResumeConvID)
		}
		return s, nil
	}
	res, err := s.call(initCtx, "thread/start", map[string]any{
		"cwd": spec.Cwd,
	})
	if err != nil {
		_ = s.Close()
		return nil, fmt.Errorf("codex thread/start: %w", err)
	}
	s.applyThreadResponse(res.Result)
	return s, nil
}

func (s *codexRPCSession) Close() error {
	s.cancel()
	err := s.proc.close()
	s.markClosed("session stopped")
	return err
}

func (s *codexRPCSession) call(ctx context.Context, method string, params any) (jsonRPCResponse, error) {
	idNum := s.rpcSeq.Add(1)
	idKey := strconv.FormatInt(idNum, 10)
	waiter := &codexPendingCall{ch: make(chan jsonRPCResponse, 1)}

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
			return jsonRPCResponse{}, errors.New("codex app-server closed")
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

func (s *codexRPCSession) failPending() {
	s.rpcMu.Lock()
	for k, w := range s.pending {
		close(w.ch)
		delete(s.pending, k)
	}
	s.rpcMu.Unlock()
}

func (s *codexRPCSession) loadModels(ctx context.Context) {
	resp, err := s.call(ctx, "model/list", map[string]any{})
	if err != nil {
		return
	}
	var payload struct {
		Data []struct {
			ID                        string `json:"id"`
			Model                     string `json:"model"`
			DisplayName               string `json:"displayName"`
			Hidden                    bool   `json:"hidden"`
			IsDefault                 bool   `json:"isDefault"`
			DefaultReasoningEffort    string `json:"defaultReasoningEffort"`
			SupportedReasoningEfforts []struct {
				ReasoningEffort string `json:"reasoningEffort"`
			} `json:"supportedReasoningEfforts"`
		} `json:"data"`
	}
	if json.Unmarshal(resp.Result, &payload) != nil {
		return
	}

	var opts []*sidekickv1.ModelOption
	var curModel, curEffort string
	var curLevels []string
	for _, m := range payload.Data {
		if m.Hidden {
			continue
		}
		id := chooseNonEmpty(m.Model, m.ID)
		if id == "" {
			continue
		}
		var lvls []string
		for _, r := range m.SupportedReasoningEfforts {
			if r.ReasoningEffort != "" {
				lvls = append(lvls, r.ReasoningEffort)
			}
		}
		if len(lvls) == 0 {
			lvls = []string{"low", "medium", "high"}
		}
		isCur := m.IsDefault || (curModel == "" && len(opts) == 0)
		if m.IsDefault {
			for _, prev := range opts {
				prev.Current = false
			}
			curModel = id
			curEffort = chooseNonEmpty(m.DefaultReasoningEffort, "medium")
			curLevels = lvls
		} else if isCur {
			curModel = id
			curEffort = chooseNonEmpty(m.DefaultReasoningEffort, "medium")
			curLevels = lvls
		}
		opts = append(opts, &sidekickv1.ModelOption{
			Id:             id,
			Provider:       "openai",
			Name:           chooseNonEmpty(m.DisplayName, id),
			Reasoning:      len(lvls) > 0,
			ThinkingLevels: lvls,
			Current:        isCur,
		})
	}
	s.mu.Lock()
	s.cfg.Model = curModel
	s.cfg.ThinkingLevel = curEffort
	s.cfg.AvailableModels = opts
	s.cfg.AvailableThinkingLevels = curLevels
	s.emitConfigLocked()
	s.mu.Unlock()
}

func mapCodexApprovalPolicyReverse(raw json.RawMessage) (sidekickv1.RuntimeMode, bool) {
	var pol string
	if json.Unmarshal(raw, &pol) != nil {
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
	switch strings.ToLower(strings.TrimSpace(pol)) {
	case "never":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_FULL_ACCESS, true
	case "on-request", "on-failure":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_AUTO, true
	case "untrusted":
		return sidekickv1.RuntimeMode_RUNTIME_MODE_APPROVAL_REQUIRED, true
	default:
		return sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED, false
	}
}

func (s *codexRPCSession) applyThreadResponse(raw json.RawMessage) {
	var parsed struct {
		ThreadID        string          `json:"threadId"`
		Model           string          `json:"model"`
		ReasoningEffort string          `json:"reasoningEffort"`
		ApprovalPolicy  json.RawMessage `json:"approvalPolicy"`
		Thread          *struct {
			ID string `json:"id"`
		} `json:"thread"`
	}
	if json.Unmarshal(raw, &parsed) != nil {
		return
	}
	tid := parsed.ThreadID
	if tid == "" && parsed.Thread != nil {
		tid = parsed.Thread.ID
	}
	if tid != "" {
		s.threadID = tid
		s.setConversationID(tid)
	}

	s.mu.Lock()
	changed := false
	if m := strings.TrimSpace(parsed.Model); m != "" {
		s.cfg.Model = m
		found := false
		for _, opt := range s.cfg.AvailableModels {
			opt.Current = opt.Id == m
			if opt.Current {
				found = true
				if len(opt.ThinkingLevels) > 0 {
					s.cfg.AvailableThinkingLevels = append([]string(nil), opt.ThinkingLevels...)
				}
			}
		}
		if !found {
			lvls := []string{"low", "medium", "high"}
			s.cfg.AvailableModels = append([]*sidekickv1.ModelOption{{
				Id:             m,
				Provider:       "openai",
				Name:           m,
				Reasoning:      true,
				ThinkingLevels: lvls,
				Current:        true,
			}}, s.cfg.AvailableModels...)
			if len(s.cfg.AvailableThinkingLevels) == 0 {
				s.cfg.AvailableThinkingLevels = lvls
			}
		}
		changed = true
	}
	if eff := strings.TrimSpace(parsed.ReasoningEffort); eff != "" {
		s.cfg.ThinkingLevel = eff
		changed = true
	}
	if mode, ok := mapCodexApprovalPolicyReverse(parsed.ApprovalPolicy); ok {
		s.cfg.RuntimeMode = mode
		changed = true
	}
	if changed {
		s.emitConfigLocked()
	}
	s.mu.Unlock()
}

func (s *codexRPCSession) SetConfig(_ context.Context, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	if req == nil {
		return s.Config(), nil
	}
	s.mu.Lock()
	if strings.TrimSpace(req.Model) != "" {
		m := strings.TrimSpace(req.Model)
		s.cfg.Model = m
		for _, opt := range s.cfg.AvailableModels {
			opt.Current = opt.Id == m
			if opt.Current && len(opt.ThinkingLevels) > 0 {
				s.cfg.AvailableThinkingLevels = append([]string(nil), opt.ThinkingLevels...)
			}
		}
		if strings.TrimSpace(req.ThinkingLevel) == "" {
			s.cfg.ThinkingLevel = clampThinkingLevel(s.cfg.ThinkingLevel, s.cfg.AvailableThinkingLevels)
		}
	}
	if strings.TrimSpace(req.ThinkingLevel) != "" {
		s.cfg.ThinkingLevel = clampThinkingLevel(strings.TrimSpace(req.ThinkingLevel), s.cfg.AvailableThinkingLevels)
	}
	if req.RuntimeMode != sidekickv1.RuntimeMode_RUNTIME_MODE_UNSPECIFIED {
		s.cfg.RuntimeMode = req.RuntimeMode
	}
	s.emitConfigLocked()
	s.mu.Unlock()
	return s.Config(), nil
}

func (s *codexRPCSession) SendPrompt(ctx context.Context, text string) error {
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return nil
	}
	cfg := s.Config()

	s.turnMu.Lock()
	activeTurn := s.turnID
	s.turnMu.Unlock()

	s.appendMessage(sidekickv1.Role_ROLE_USER, "", "", &sidekickv1.Part{
		Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: trimmed}},
	})

	inputItem := []map[string]any{{"type": "text", "text": trimmed}}
	if activeTurn != "" && cfg != nil && cfg.IsRunning {
		s.streamMu.Lock()
		s.curStatus = "已插队引导…"
		draft := &sidekickv1.StreamingDraft{
			Active:   true,
			Thinking: strings.TrimSpace(s.curThinking.String()),
			Text:     s.curText.String(),
			Status:   s.curStatus,
			Model:    cfg.GetModel(),
		}
		s.streamMu.Unlock()
		s.updateDraftCoalesced(draft)
		_, err := s.call(ctx, "turn/steer", map[string]any{
			"threadId":       s.threadID,
			"expectedTurnId": activeTurn,
			"input":          inputItem,
		})
		return err
	}

	s.setRunning(true)
	s.streamMu.Lock()
	s.curThinking.Reset()
	s.curText.Reset()
	s.curStatus = "思考中…"
	s.streamMu.Unlock()
	s.updateDraftCoalesced(&sidekickv1.StreamingDraft{
		Active: true,
		Model:  cfg.GetModel(),
		Status: "思考中…",
	})

	params := map[string]any{
		"threadId": s.threadID,
		"input":    inputItem,
		"summary":  "detailed",
	}
	if cfg.GetModel() != "" {
		params["model"] = cfg.GetModel()
	}
	if cfg.GetThinkingLevel() != "" {
		params["effort"] = cfg.GetThinkingLevel()
	}
	params["approvalPolicy"] = mapCodexApprovalPolicy(cfg.GetRuntimeMode())

	res, err := s.call(ctx, "turn/start", params)
	if err != nil {
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false})
		s.setRunning(false)
		return err
	}
	var started struct {
		Turn struct {
			ID string `json:"id"`
		} `json:"turn"`
	}
	if json.Unmarshal(res.Result, &started) == nil && started.Turn.ID != "" {
		s.turnMu.Lock()
		s.turnID = started.Turn.ID
		s.turnMu.Unlock()
	}
	return nil
}

func (s *codexRPCSession) Interrupt(ctx context.Context) error {
	s.turnMu.Lock()
	tid := s.turnID
	s.turnMu.Unlock()
	if tid == "" {
		return nil
	}
	_, err := s.call(ctx, "turn/interrupt", map[string]any{
		"threadId": s.threadID,
		"turnId":   tid,
	})
	return err
}

func (s *codexRPCSession) RespondRequest(_ context.Context, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.RequestId) == "" {
		return errors.New("missing request_id")
	}
	s.srvReqMu.Lock()
	sr, ok := s.srvReqs[req.RequestId]
	delete(s.srvReqs, req.RequestId)
	s.srvReqMu.Unlock()
	if !ok {
		return fmt.Errorf("request %s not found", req.RequestId)
	}

	var result any
	switch sr.method {
	case "item/tool/requestUserInput":
		answers := make(map[string]map[string]any)
		for _, a := range req.Answers {
			vals := append([]string(nil), a.SelectedValues...)
			if strings.TrimSpace(a.CustomText) != "" {
				vals = append(vals, strings.TrimSpace(a.CustomText))
			}
			answers[a.QuestionId] = map[string]any{"answers": vals}
		}
		if len(answers) == 0 && strings.TrimSpace(req.Feedback) != "" && len(sr.questionIDs) > 0 {
			answers[sr.questionIDs[0]] = map[string]any{"answers": []string{strings.TrimSpace(req.Feedback)}}
		}
		result = map[string]any{"answers": answers}
	default:
		dec := strings.TrimSpace(req.Decision)
		if req.Cancelled {
			dec = "cancel"
		} else if dec == "" {
			dec = "decline"
		}
		if dec == "acceptForSession" && sr.tool != "" {
			s.markToolApprovedForSession(sr.tool)
		}
		result = map[string]any{"decision": dec}
	}

	s.resolveRequest(req.RequestId)
	var rawID any
	_ = json.Unmarshal(sr.rpcID, &rawID)
	return s.proc.writeLine(map[string]any{
		"jsonrpc": "2.0",
		"id":      rawID,
		"result":  result,
	})
}

func (s *codexRPCSession) handleLine(raw []byte) {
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
	if msg.Method != "" {
		s.handleNotification(msg.Method, msg.Params)
	}
}

func (s *codexRPCSession) upsertCodexToolCall(itemID, name, inputJSON string, status sidekickv1.ToolCallStatus) {
	if itemID == "" {
		return
	}
	model := s.Config().GetModel()
	s.streamMu.Lock()
	seq := s.itemCallSeq[itemID]
	meta := s.itemMeta[itemID]
	if strings.TrimSpace(name) != "" {
		meta.name = strings.TrimSpace(name)
	}
	if strings.TrimSpace(inputJSON) != "" && strings.TrimSpace(inputJSON) != "null" {
		meta.input = strings.TrimSpace(inputJSON)
	}
	effName := chooseNonEmpty(meta.name, "tool")
	effInput := chooseNonEmpty(meta.input, "{}")
	s.itemMeta[itemID] = meta
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
			CallId:    itemID,
			Name:      effName,
			InputJson: effInput,
			Status:    status,
		}},
	}
	if seq > 0 {
		if msg := s.updateMessage(seq, sidekickv1.Role_ROLE_ASSISTANT, itemID+"-call", model, part); msg != nil && msg.Seq != seq {
			s.streamMu.Lock()
			s.itemCallSeq[itemID] = msg.Seq
			s.streamMu.Unlock()
		}
		return
	}
	if msg := s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, itemID+"-call", model, part); msg != nil {
		s.streamMu.Lock()
		s.itemCallSeq[itemID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *codexRPCSession) upsertCodexToolResult(itemID, output string, isError bool) {
	if itemID == "" {
		return
	}
	outStr := tailString(output, 16*1024)
	s.streamMu.Lock()
	seq := s.itemResultSeq[itemID]
	s.streamMu.Unlock()

	part := &sidekickv1.Part{
		Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
			CallId:  itemID,
			Output:  outStr,
			IsError: isError,
		}},
	}
	if seq > 0 {
		if msg := s.updateMessage(seq, sidekickv1.Role_ROLE_TOOL, itemID+"-res", "", part); msg != nil && msg.Seq != seq {
			s.streamMu.Lock()
			s.itemResultSeq[itemID] = msg.Seq
			s.streamMu.Unlock()
		}
		return
	}
	if msg := s.appendMessage(sidekickv1.Role_ROLE_TOOL, itemID+"-res", "", part); msg != nil {
		s.streamMu.Lock()
		s.itemResultSeq[itemID] = msg.Seq
		s.streamMu.Unlock()
	}
}

func (s *codexRPCSession) appendLiveOutputDelta(itemID, delta string) {
	if itemID == "" || delta == "" {
		return
	}
	s.streamMu.Lock()
	b := s.itemLiveOut[itemID]
	if b == nil {
		b = &strings.Builder{}
		s.itemLiveOut[itemID] = b
	}
	b.WriteString(delta)
	if b.Len() > 24*1024 {
		trimmed := tailString(b.String(), 16*1024)
		b.Reset()
		b.WriteString(trimmed)
	}
	last := s.itemLastEmit[itemID]
	shouldEmit := time.Since(last) >= 100*time.Millisecond
	snapshot := ""
	if shouldEmit {
		s.itemLastEmit[itemID] = time.Now()
		snapshot = b.String()
	}
	s.streamMu.Unlock()
	if shouldEmit {
		s.upsertCodexToolResult(itemID, snapshot, false)
	}
}

func (s *codexRPCSession) handleNotification(method string, params json.RawMessage) {
	switch method {
	case "turn/started":
		var p struct {
			Turn struct {
				ID string `json:"id"`
			} `json:"turn"`
		}
		if json.Unmarshal(params, &p) == nil && p.Turn.ID != "" {
			s.turnMu.Lock()
			s.turnID = p.Turn.ID
			s.turnMu.Unlock()
		}
		s.streamMu.Lock()
		s.lastTurnErr = ""
		s.streamMu.Unlock()
		s.setRunning(true)

	case "item/reasoning/summaryPartAdded":
		s.streamMu.Lock()
		if s.curThinking.Len() > 0 {
			s.curThinking.WriteString("\n\n")
		}
		s.streamMu.Unlock()

	case "item/reasoning/summaryTextDelta", "item/reasoning/textDelta":
		var p struct {
			Delta string `json:"delta"`
		}
		if json.Unmarshal(params, &p) == nil && p.Delta != "" {
			s.streamMu.Lock()
			s.curThinking.WriteString(p.Delta)
			s.curStatus = "思考中…"
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    s.Config().GetModel(),
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}

	case "item/agentMessage/delta":
		var p struct {
			Delta string `json:"delta"`
		}
		if json.Unmarshal(params, &p) == nil && p.Delta != "" {
			s.streamMu.Lock()
			s.curText.WriteString(p.Delta)
			s.curStatus = "正在生成回复…"
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    s.Config().GetModel(),
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}

	case "item/started":
		var p struct {
			Item struct {
				ID        string          `json:"id"`
				Type      string          `json:"type"`
				Command   string          `json:"command"`
				Cwd       string          `json:"cwd"`
				Tool      string          `json:"tool"`
				Server    string          `json:"server"`
				Query     string          `json:"query"`
				Arguments json.RawMessage `json:"arguments"`
				Changes   json.RawMessage `json:"changes"`
			} `json:"item"`
		}
		if json.Unmarshal(params, &p) == nil && p.Item.Type != "" && p.Item.Type != "agentMessage" && p.Item.Type != "reasoning" && p.Item.Type != "userMessage" {
			it := p.Item
			callID := chooseNonEmpty(it.ID, s.nextID("item"))
			toolName, inJSON, statusLabel := normalizeCodexStartedTool(it.Type, it.Command, it.Cwd, it.Tool, it.Server, it.Query, it.Arguments, it.Changes)
			if toolName != "" {
				s.upsertCodexToolCall(callID, toolName, inJSON, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
			}
			s.streamMu.Lock()
			s.curStatus = statusLabel
			draft := &sidekickv1.StreamingDraft{
				Active:   true,
				Thinking: strings.TrimSpace(s.curThinking.String()),
				Text:     s.curText.String(),
				Status:   s.curStatus,
				Model:    s.Config().GetModel(),
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}

	case "item/commandExecution/outputDelta", "item/fileChange/outputDelta":
		var p struct {
			ItemID string `json:"itemId"`
			Delta  string `json:"delta"`
		}
		if json.Unmarshal(params, &p) == nil && p.ItemID != "" && p.Delta != "" {
			s.appendLiveOutputDelta(p.ItemID, p.Delta)
		}

	case "item/mcpToolCall/progress":
		var p struct {
			ItemID  string `json:"itemId"`
			Message string `json:"message"`
		}
		if json.Unmarshal(params, &p) == nil && p.ItemID != "" && p.Message != "" {
			s.appendLiveOutputDelta(p.ItemID, p.Message+"\n")
		}

	case "item/completed":
		s.commitCodexItem(params)

	case "error":
		var p struct {
			WillRetry bool `json:"willRetry"`
			Error     struct {
				Message string `json:"message"`
			} `json:"error"`
		}
		if json.Unmarshal(params, &p) == nil && !p.WillRetry && strings.TrimSpace(p.Error.Message) != "" {
			errMsg := strings.TrimSpace(p.Error.Message)
			s.streamMu.Lock()
			s.lastTurnErr = errMsg
			s.streamMu.Unlock()
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", s.Config().GetModel(), &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "⚠️ Codex 错误：" + errMsg}},
			})
		}

	case "turn/completed":
		var p struct {
			Turn struct {
				Status string `json:"status"`
				Error  *struct {
					Message string `json:"message"`
				} `json:"error"`
			} `json:"turn"`
		}
		_ = json.Unmarshal(params, &p)
		if p.Turn.Status == "failed" && p.Turn.Error != nil && strings.TrimSpace(p.Turn.Error.Message) != "" {
			errMsg := strings.TrimSpace(p.Turn.Error.Message)
			s.streamMu.Lock()
			dup := s.lastTurnErr == errMsg
			s.streamMu.Unlock()
			if !dup {
				s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, "", s.Config().GetModel(), &sidekickv1.Part{
					Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "⚠️ Codex 错误：" + errMsg}},
				})
			}
		}
		s.turnMu.Lock()
		s.turnID = ""
		s.turnMu.Unlock()
		s.streamMu.Lock()
		s.curThinking.Reset()
		s.curText.Reset()
		s.curStatus = ""
		s.lastTurnErr = ""
		clear(s.itemLiveOut)
		clear(s.itemLastEmit)
		s.streamMu.Unlock()
		s.updateDraftCoalesced(&sidekickv1.StreamingDraft{Active: false, Model: s.Config().GetModel()})
		s.flushDraftNow()
		s.setRunning(false)
	}
}

func normalizeCodexStartedTool(itemType, command, cwd, tool, server, query string, args, changes json.RawMessage) (toolName, inputJSON, statusLabel string) {
	switch itemType {
	case "commandExecution":
		raw, _ := json.Marshal(map[string]string{"command": command, "cwd": cwd})
		label := "正在运行命令…"
		if s := strings.TrimSpace(command); s != "" {
			if len(s) > 36 {
				s = s[:36] + "…"
			}
			label = "运行 " + s
		}
		return "exec_command", string(raw), label
	case "webSearch":
		raw, _ := json.Marshal(map[string]string{"query": query})
		return "web_search", string(raw), "正在搜索网页…"
	case "fileChange", "dynamicToolCall", "mcpToolCall", "collabAgentToolCall":
		name := chooseNonEmpty(tool, itemType)
		if itemType == "mcpToolCall" && server != "" && tool != "" {
			name = server + "." + tool
		}
		in := strings.TrimSpace(string(args))
		if in == "" || in == "null" {
			in = strings.TrimSpace(string(changes))
		}
		if in == "" || in == "null" {
			in = "{}"
		}
		return name, in, "正在执行 " + name + "…"
	default:
		return "", "", "正在执行 " + itemType + "…"
	}
}

func codexItemIsError(status string, exitCode *int, errRaw json.RawMessage) bool {
	s := strings.ToLower(strings.TrimSpace(status))
	if s == "failed" || s == "declined" {
		return true
	}
	if exitCode != nil && *exitCode != 0 {
		return true
	}
	return len(errRaw) > 0 && string(errRaw) != "null" && strings.TrimSpace(string(errRaw)) != ""
}

func (s *codexRPCSession) commitCodexItem(params json.RawMessage) {
	var p struct {
		Item struct {
			ID               string          `json:"id"`
			Type             string          `json:"type"`
			Text             string          `json:"text"`
			Summary          []string        `json:"summary"`
			Content          []string        `json:"content"`
			Command          string          `json:"command"`
			Cwd              string          `json:"cwd"`
			Status           string          `json:"status"`
			AggregatedOutput string          `json:"aggregatedOutput"`
			ExitCode         *int            `json:"exitCode"`
			Tool             string          `json:"tool"`
			Server           string          `json:"server"`
			Query            string          `json:"query"`
			Arguments        json.RawMessage `json:"arguments"`
			Changes          json.RawMessage `json:"changes"`
			Error            json.RawMessage `json:"error"`
			Result           json.RawMessage `json:"result"`
		} `json:"item"`
	}
	if json.Unmarshal(params, &p) != nil {
		return
	}
	it := p.Item
	model := s.Config().GetModel()
	switch it.Type {
	case "reasoning":
		txt := strings.TrimSpace(strings.Join(append(it.Summary, it.Content...), "\n"))
		if txt != "" {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, it.ID, model, &sidekickv1.Part{
				Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: txt}},
			})
			s.streamMu.Lock()
			s.curThinking.Reset()
			draft := &sidekickv1.StreamingDraft{
				Active: true,
				Text:   s.curText.String(),
				Status: s.curStatus,
				Model:  model,
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}
	case "agentMessage":
		if strings.TrimSpace(it.Text) != "" {
			s.appendMessage(sidekickv1.Role_ROLE_ASSISTANT, it.ID, model, &sidekickv1.Part{
				Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: it.Text}},
			})
			s.streamMu.Lock()
			s.curText.Reset()
			s.curThinking.Reset()
			draft := &sidekickv1.StreamingDraft{
				Active: true,
				Status: s.curStatus,
				Model:  model,
			}
			s.streamMu.Unlock()
			s.updateDraftCoalesced(draft)
		}
	case "commandExecution":
		inJSON, _ := json.Marshal(map[string]string{"command": it.Command, "cwd": it.Cwd})
		callID := chooseNonEmpty(it.ID, s.nextID("cmd"))
		isErr := codexItemIsError(it.Status, it.ExitCode, nil)
		st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
		if isErr {
			st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
		}
		s.upsertCodexToolCall(callID, "exec_command", string(inJSON), st)
		s.streamMu.Lock()
		live := ""
		if b := s.itemLiveOut[callID]; b != nil {
			live = b.String()
		}
		delete(s.itemLiveOut, callID)
		delete(s.itemLastEmit, callID)
		s.streamMu.Unlock()
		out := chooseNonEmpty(it.AggregatedOutput, live)
		if out != "" || it.ExitCode != nil || isErr {
			s.upsertCodexToolResult(callID, out, isErr)
		}
	case "fileChange", "dynamicToolCall", "mcpToolCall", "webSearch", "collabAgentToolCall":
		callID := chooseNonEmpty(it.ID, s.nextID("tool"))
		toolName, inJSON, _ := normalizeCodexStartedTool(it.Type, it.Command, it.Cwd, it.Tool, it.Server, it.Query, it.Arguments, it.Changes)
		isErr := codexItemIsError(it.Status, nil, it.Error)
		st := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
		if isErr {
			st = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
		}
		s.upsertCodexToolCall(callID, toolName, inJSON, st)
		s.streamMu.Lock()
		live := ""
		if b := s.itemLiveOut[callID]; b != nil {
			live = b.String()
		}
		delete(s.itemLiveOut, callID)
		delete(s.itemLastEmit, callID)
		s.streamMu.Unlock()
		out := chooseNonEmpty(it.AggregatedOutput, chooseNonEmpty(live, strings.TrimSpace(string(it.Result))))
		if isErr && len(it.Error) > 0 && string(it.Error) != "null" {
			out = chooseNonEmpty(out, strings.TrimSpace(string(it.Error)))
		}
		if out != "" || it.Status != "" {
			s.upsertCodexToolResult(callID, chooseNonEmpty(out, it.Status), isErr)
		}
	}
}

func (s *codexRPCSession) handleServerRequest(msg jsonRPCResponse) {
	reqID := s.nextID("codex-req")
	if msg.Method == "item/tool/requestUserInput" {
		var p struct {
			Questions []struct {
				ID       string `json:"id"`
				Header   string `json:"header"`
				Question string `json:"question"`
				IsOther  bool   `json:"isOther"`
				Options  []struct {
					Label       string `json:"label"`
					Description string `json:"description"`
				} `json:"options"`
			} `json:"questions"`
		}
		_ = json.Unmarshal(msg.Params, &p)
		s.srvReqMu.Lock()
		s.srvReqs[reqID] = codexServerReq{rpcID: msg.ID, method: msg.Method}
		s.srvReqMu.Unlock()

		var qs []*sidekickv1.RuntimeQuestion
		var qIDs []string
		for _, q := range p.Questions {
			qid := chooseNonEmpty(q.ID, q.Question)
			qIDs = append(qIDs, qid)
			var opts []*sidekickv1.RuntimeRequestOption
			for _, o := range q.Options {
				opts = append(opts, &sidekickv1.RuntimeRequestOption{
					Id:          o.Label,
					Label:       o.Label,
					Description: o.Description,
				})
			}
			qs = append(qs, &sidekickv1.RuntimeQuestion{
				Id:                qid,
				Header:            q.Header,
				Question:          q.Question,
				Options:           opts,
				AllowCustomAnswer: q.IsOther || len(opts) == 0,
			})
		}
		s.srvReqMu.Lock()
		sr := s.srvReqs[reqID]
		sr.questionIDs = qIDs
		s.srvReqs[reqID] = sr
		s.srvReqMu.Unlock()
		s.openRequest(&sidekickv1.RuntimeRequest{
			RequestId:   reqID,
			Kind:        sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_USER_INPUT,
			Title:       "等待你的回答",
			Dismissible: true,
			Questions:   qs,
		})
		return
	}

	// Command / file-change / permissions approval requests.
	var p struct {
		Command string `json:"command"`
		Reason  string `json:"reason"`
	}
	_ = json.Unmarshal(msg.Params, &p)
	toolName := "command"
	title := "允许执行命令？"
	if strings.Contains(msg.Method, "fileChange") || strings.Contains(msg.Method, "Patch") {
		toolName = "file_change"
		title = "允许修改文件？"
	} else if strings.Contains(msg.Method, "permissions") {
		toolName = "permissions"
		title = "请求额外权限"
	}
	if s.isToolApprovedForSession(toolName) {
		var rawID any
		_ = json.Unmarshal(msg.ID, &rawID)
		_ = s.proc.writeLine(map[string]any{
			"jsonrpc": "2.0",
			"id":      rawID,
			"result":  map[string]any{"decision": "accept"},
		})
		return
	}

	s.srvReqMu.Lock()
	s.srvReqs[reqID] = codexServerReq{rpcID: msg.ID, method: msg.Method, tool: toolName}
	s.srvReqMu.Unlock()

	s.openRequest(&sidekickv1.RuntimeRequest{
		RequestId: reqID,
		Kind:      sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL,
		Title:     title,
		Detail:    chooseNonEmpty(p.Command, p.Reason),
		ToolName:  toolName,
		ApprovalOptions: []*sidekickv1.RuntimeRequestOption{
			{Id: "accept", Label: "允许一次"},
			{Id: "acceptForSession", Label: "本会话允许"},
			{Id: "decline", Label: "拒绝"},
		},
		Dismissible: true,
	})
}
