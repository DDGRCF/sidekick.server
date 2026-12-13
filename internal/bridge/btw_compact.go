package bridge

import (
	"context"
	"errors"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

const (
	maxBtwQuestionBytes     = 32 * 1024
	maxCompactInstrBytes    = 4 * 1024
	btwFallbackScreenLines  = 80
	btwFallbackMaxKeepLines = 40
)

// BtwQuery answers an out-of-band `/btw` side question without mutating the main conversation
// or modifying files. Works across live native RPC sessions, live mux/PTY sessions, and history-only sessions.
func (s *Service) BtwQuery(ctx context.Context, deviceID string, req *sidekickv1.BtwQueryRequest) (*sidekickv1.BtwQueryResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "btw_query request is required", nil)
	}
	question := strings.TrimSpace(req.GetQuestion())
	if question == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "用法：/btw <问题>", nil)
	}
	if len(question) > maxBtwQuestionBytes {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "旁白问题长度超过限制", nil)
	}

	sid := strings.TrimSpace(req.GetSessionId())
	if sid != "" {
		sid = s.resolveInputTarget(ctx, sid)
	}

	var (
		rawTool     string
		canonTool   string
		cwd         string
		model       string
		convID      string
		fallbackCtx string
		msgs        []*sidekickv1.Message
	)

	if sid != "" && s.Runtime != nil {
		if rtSess := s.Runtime.Get(sid); rtSess != nil {
			rawTool = rtSess.Tool()
			canonTool = runtime.CanonicalTool(rawTool)
			if !s.Cfg.ValidateTool(rawTool) && !s.Cfg.ValidateTool(canonTool) {
				s.auditAction(deviceID, "btw", sid, len(question), rawTool, false, "tool not allowed")
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
			}
			cwd = rtSess.Cwd()
			if cfg := rtSess.Config(); cfg != nil {
				model = strings.TrimSpace(cfg.GetModel())
			}
			if snap := rtSess.ProtoSession(); snap != nil && snap.GetConversation() != nil {
				convID = snap.GetConversation().GetId()
			}
			msgs, _, _ = rtSess.MessagesPage(0, 0, 60)
		}
	}

	if canonTool == "" {
		if sid != "" {
			srcTool, srcConvID, srcCwd, _ := s.resolveHandoverSource(ctx, sid, strings.TrimSpace(req.GetCwd()))
			rawTool = srcTool
			convID = srcConvID
			cwd = srcCwd
		}
		if rawTool == "" {
			rawTool = strings.TrimSpace(req.GetTool())
		}
		if convID == "" {
			convID = strings.TrimSpace(req.GetConversationId())
		}
		if cwd == "" {
			cwd = strings.TrimSpace(req.GetCwd())
		}
		canonTool = runtime.CanonicalTool(rawTool)
		if canonTool == "" {
			s.auditAction(deviceID, "btw", sid, len(question), "", false, "tool unresolved")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "无法识别当前会话所属 Agent 工具", nil)
		}
		if !s.Cfg.ValidateTool(rawTool) && !s.Cfg.ValidateTool(canonTool) {
			s.auditAction(deviceID, "btw", sid, len(question), rawTool, false, "tool not allowed")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
		}
		if cwd != "" {
			resolvedCwd, err := s.validateWorkspace(cwd)
			if err != nil {
				s.auditAction(deviceID, "btw", sid, len(question), cwd, false, err.Error())
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "workspace is not allowlisted", err)
			}
			cwd = resolvedCwd
		}
		if s.History != nil && convID != "" {
			histTool := rawTool
			if !s.History.SupportsStructured(histTool) && s.History.SupportsStructured(canonTool) {
				histTool = canonTool
			}
			if s.History.SupportsStructured(histTool) {
				if hMsgs, _, _, _, err := s.History.GetMessagesPage(ctx, histTool, convID, 0, 0, 60); err == nil && len(hMsgs) > 0 {
					msgs = hMsgs
				}
			}
		}
		if len(msgs) == 0 && sid != "" {
			if capOut, err := s.Capture(ctx, sid, btwFallbackScreenLines); err == nil && len(capOut.ANSI) > 0 {
				cleaned := dialogAnsiRe.ReplaceAllString(string(capOut.ANSI), "")
				var lines []string
				for _, line := range strings.Split(strings.ReplaceAll(cleaned, "\r\n", "\n"), "\n") {
					if t := strings.TrimRight(line, " \t"); t != "" {
						lines = append(lines, t)
					}
				}
				if len(lines) > btwFallbackMaxKeepLines {
					lines = lines[len(lines)-btwFallbackMaxKeepLines:]
				}
				fallbackCtx = strings.Join(lines, "\n")
			}
		}
		if model == "" && canonTool == "pi" && sid != "" {
			if cfg, err := s.GetSessionConfig(ctx, sid); err == nil && cfg != nil {
				model = strings.TrimSpace(cfg.GetModel())
			}
		}
	}

	history := make([]runtime.BtwTurn, 0, len(req.GetHistory()))
	for _, h := range req.GetHistory() {
		if h == nil || strings.TrimSpace(h.GetText()) == "" {
			continue
		}
		history = append(history, runtime.BtwTurn{
			Role: h.GetRole(),
			Text: h.GetText(),
		})
	}

	in := runtime.BtwInput{
		Tool:            canonTool,
		Model:           model,
		Cwd:             cwd,
		Messages:        msgs,
		FallbackContext: fallbackCtx,
		Question:        question,
		QuoteAuthor:     strings.TrimSpace(req.GetQuoteAuthor()),
		QuoteExcerpt:    strings.TrimSpace(req.GetQuoteExcerpt()),
		History:         history,
	}

	var (
		answer string
		err    error
	)
	if s.Runtime != nil {
		answer, err = s.Runtime.ExecuteBtw(ctx, in)
	} else {
		answer, err = runtime.ExecuteBtw(ctx, in)
	}
	if err != nil {
		s.auditAction(deviceID, "btw", sid, len(question), canonTool, false, err.Error())
		switch {
		case strings.Contains(err.Error(), "暂不支持"):
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, err.Error(), err)
		case strings.Contains(err.Error(), "用法："):
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, err.Error(), err)
		default:
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
		}
	}

	s.auditAction(deviceID, "btw", sid, len(question), canonTool, true, "")
	return &sidekickv1.BtwQueryResponse{
		Answer: answer,
		Model:  model,
		Tool:   canonTool,
	}, nil
}

// CompactSession triggers context compaction on a live RPC or mux session without
// going through the normal user prompt bubble path.
func (s *Service) CompactSession(ctx context.Context, deviceID string, req *sidekickv1.CompactSessionRequest) (*sidekickv1.CompactSessionResponse, error) {
	if req == nil || strings.TrimSpace(req.GetSessionId()) == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id is required", nil)
	}
	sid := s.resolveInputTarget(ctx, strings.TrimSpace(req.GetSessionId()))
	instructions := strings.TrimSpace(req.GetInstructions())
	if len(instructions) > maxCompactInstrBytes {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "compact instructions exceed limit", nil)
	}

	if s.Runtime != nil {
		release, gateErr := s.reserveRPC(sid, false)
		if gateErr != nil {
			return nil, gateErr
		}
		defer release()
		if rtSess := s.Runtime.Get(sid); rtSess != nil {
			if !s.Cfg.ValidateTool(rtSess.Tool()) {
				s.auditAction(deviceID, "compact", sid, len(instructions), rtSess.Tool(), false, "tool not allowed")
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
			}
			if cfg := rtSess.Config(); cfg != nil && cfg.GetIsRunning() {
				s.auditAction(deviceID, "compact", sid, len(instructions), rtSess.Tool(), false, "session busy")
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE, "当前会话正在执行任务，请等待完成后再压缩上下文", nil)
			}
			if err := rtSess.Compact(ctx, instructions); err != nil {
				s.auditAction(deviceID, "compact", sid, len(instructions), rtSess.Tool(), false, err.Error())
				code := sidekickv1.ErrorCode_ERROR_CODE_INTERNAL
				if errors.Is(err, runtime.ErrCompactBusy) {
					code = sidekickv1.ErrorCode_ERROR_CODE_UNAVAILABLE
				}
				return nil, newErr(code, err.Error(), err)
			}
			s.auditAction(deviceID, "compact", sid, len(instructions), rtSess.Tool(), true, "")
			return &sidekickv1.CompactSessionResponse{
				Started: true,
				Status:  "正在压缩上下文…",
			}, nil
		}
	}

	b, ms, err := s.findSessionBackend(ctx, sid)
	if err != nil {
		s.auditAction(deviceID, "compact", sid, len(instructions), "", false, err.Error())
		return nil, err
	}
	if !s.Cfg.ValidateTool(ms.Tool) {
		s.auditAction(deviceID, "compact", sid, len(instructions), ms.Tool, false, "tool not allowed")
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	cmd := "/compact"
	if instructions != "" {
		cmd = "/compact " + instructions
	}
	if err := b.Input(ctx, sid, cmd, true, ms.Tool == "gemini"); err != nil {
		s.auditAction(deviceID, "compact", sid, len(instructions), ms.Tool, false, err.Error())
		return nil, mapMuxErr(err)
	}
	s.auditAction(deviceID, "compact", sid, len(instructions), ms.Tool, true, "")
	return &sidekickv1.CompactSessionResponse{
		Started: true,
		Status:  "已向终端会话发送 /compact",
	}, nil
}
