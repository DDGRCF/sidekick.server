package bridge

import (
	"context"
	"fmt"
	"regexp"
	"strings"
	"unicode/utf8"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

const (
	maxHandoverNoteBytes    = 32 * 1024
	maxHandoverContextBytes = 2400
	maxHandoverTurnBytes    = 600
	maxHandoverTurns        = 6
)

var handoverAnsiRe = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]`)

// HandoverSession transfers work from source_session_id to another agent (or existing live session)
// on the same machine, bundling optional user instructions and recent conversation/terminal context.
func (s *Service) HandoverSession(ctx context.Context, deviceID string, req *sidekickv1.HandoverSessionRequest) (*sidekickv1.HandoverSessionResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "handover request is required", nil)
	}
	sourceSID := strings.TrimSpace(req.GetSourceSessionId())
	targetTool := strings.TrimSpace(req.GetTargetTool())
	targetSID := strings.TrimSpace(req.GetTargetSessionId())
	if sourceSID == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "source_session_id is required", nil)
	}
	if targetTool == "" && targetSID == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "target_tool or target_session_id is required", nil)
	}
	note := strings.TrimSpace(req.GetHandoverNote())
	if len(note) > maxHandoverNoteBytes {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "handover note too large", nil)
	}

	srcTool, srcConvID, rawCwd, sessions := s.resolveHandoverSource(ctx, sourceSID, strings.TrimSpace(req.GetCwd()))
	if rawCwd == "" {
		s.auditAction(deviceID, "handover", sourceSID, len(note), targetTool, false, "source workspace not found")
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "source session workspace not found", nil)
	}
	resolvedCwd, err := s.Cfg.ValidateWorkspace(rawCwd)
	if err != nil {
		s.auditAction(deviceID, "handover", sourceSID, len(note), rawCwd, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "source workspace is not allowlisted", err)
	}

	var targetSess *sidekickv1.Session
	if targetSID != "" {
		if targetSID == sourceSID {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "cannot handover a session to itself", nil)
		}
		for _, ls := range sessions {
			if ls.GetId() == targetSID {
				targetSess = ls
				break
			}
		}
		if targetSess == nil || !targetSess.GetLive() {
			s.auditAction(deviceID, "handover", targetSID, len(note), sourceSID, false, "target session not live")
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "target session not live", nil)
		}
		if targetSess.GetCwd() != "" {
			if _, cerr := s.Cfg.ValidateWorkspace(targetSess.GetCwd()); cerr != nil {
				s.auditAction(deviceID, "handover", targetSID, len(note), targetSess.GetCwd(), false, cerr.Error())
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "target workspace is not allowlisted", cerr)
			}
		}
		if targetTool != "" && !strings.EqualFold(targetSess.GetTool(), targetTool) {
			return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "target_session_id does not match target_tool", nil)
		}
		targetTool = targetSess.GetTool()
	} else {
		launched, err := s.StartSession(ctx, deviceID, targetTool, resolvedCwd, "", "")
		if err != nil {
			s.auditAction(deviceID, "handover", sourceSID, len(note), targetTool, false, err.Error())
			return nil, err
		}
		targetSess = launched
	}

	var recentCtx string
	if req.GetIncludeContext() {
		recentCtx = s.collectHandoverContext(ctx, srcTool, srcConvID, sourceSID)
	}
	if note == "" && recentCtx == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "handover note or recent context is required", nil)
	}

	sourceLabel := srcTool
	if sourceLabel == "" {
		sourceLabel = "unknown"
	}
	var b strings.Builder
	b.WriteString("[Sidekick Handover]\n")
	fmt.Fprintf(&b, "source_agent: %s\n", sourceLabel)
	fmt.Fprintf(&b, "source_session_id: %s\n", sourceSID)
	if srcConvID != "" {
		fmt.Fprintf(&b, "source_conversation_id: %s\n", srcConvID)
	}
	fmt.Fprintf(&b, "target_agent: %s\n", targetTool)
	fmt.Fprintf(&b, "target_session_id: %s\n", targetSess.GetId())
	fmt.Fprintf(&b, "workspace: %s", resolvedCwd)
	if note != "" {
		b.WriteString("\n\n## Handover Instructions\n")
		b.WriteString(note)
	}
	if recentCtx != "" {
		b.WriteString("\n\n## Recent Context\n")
		b.WriteString(recentCtx)
	}
	prompt := b.String()

	if err := s.Input(ctx, deviceID, targetSess.GetId(), prompt, true); err != nil {
		s.auditAction(deviceID, "handover", targetSess.GetId(), len(prompt), sourceSID+"->"+targetTool, false, err.Error())
		return nil, err
	}

	s.auditAction(deviceID, "handover", targetSess.GetId(), len(prompt), sourceSID+"->"+targetTool, true, "")
	return &sidekickv1.HandoverSessionResponse{
		TargetSession:    targetSess,
		HandedOverPrompt: prompt,
	}, nil
}

func (s *Service) resolveHandoverSource(ctx context.Context, sourceSID, fallbackCwd string) (tool, convID, cwd string, sessions []*sidekickv1.Session) {
	sessions, _ = s.ListSessions(ctx)
	for _, ls := range sessions {
		if ls.GetId() == sourceSID {
			tool = ls.GetTool()
			if ls.GetConversation() != nil {
				convID = ls.GetConversation().GetId()
			}
			cwd = ls.GetCwd()
			break
		}
	}
	if (cwd == "" || tool == "") && s.StateDir != "" {
		if psList, err := state.List(s.StateDir); err == nil {
			for _, ps := range psList {
				if ps.Key == sourceSID || (ps.Conversation != nil && ps.Conversation.ID == sourceSID) {
					if tool == "" {
						tool = ps.Tool
					}
					if convID == "" && ps.Conversation != nil {
						convID = ps.Conversation.ID
					}
					if cwd == "" {
						cwd = ps.Cwd
					}
					break
				}
			}
		}
	}
	if cwd == "" {
		cwd = fallbackCwd
	}
	if cwd == "" && len(s.Cfg.Workspaces) == 1 {
		cwd = s.Cfg.Workspaces[0]
	}
	return tool, convID, cwd, sessions
}

func (s *Service) collectHandoverContext(ctx context.Context, srcTool, srcConvID, sourceSID string) string {
	if s.History != nil && srcTool != "" && srcConvID != "" && s.History.SupportsStructured(srcTool) {
		msgs, _, err := s.History.GetMessages(ctx, srcTool, srcConvID, 0, 100)
		if err == nil && len(msgs) > 0 {
			var turns []string
			start := len(msgs) - maxHandoverTurns
			if start < 0 {
				start = 0
			}
			for _, m := range msgs[start:] {
				var texts []string
				for _, p := range m.GetParts() {
					if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.GetText()) != "" {
						texts = append(texts, strings.TrimSpace(tp.GetText()))
					}
				}
				if len(texts) == 0 {
					continue
				}
				role := "ASSISTANT"
				if m.GetRole() == sidekickv1.Role_ROLE_USER {
					role = "USER"
				}
				body := truncateUTF8(strings.Join(texts, "\n"), maxHandoverTurnBytes)
				turns = append(turns, fmt.Sprintf("[%s] %s", role, body))
			}
			if len(turns) > 0 {
				return truncateUTF8(strings.Join(turns, "\n\n"), maxHandoverContextBytes)
			}
		}
	}

	capOut, err := s.Capture(ctx, sourceSID, 60)
	if err != nil || len(capOut.ANSI) == 0 {
		return ""
	}
	cleaned := handoverAnsiRe.ReplaceAllString(string(capOut.ANSI), "")
	var lines []string
	for _, line := range strings.Split(strings.ReplaceAll(cleaned, "\r\n", "\n"), "\n") {
		if t := strings.TrimRight(line, " \t"); t != "" {
			lines = append(lines, t)
		}
	}
	if len(lines) == 0 {
		return ""
	}
	if len(lines) > 20 {
		lines = lines[len(lines)-20:]
	}
	joined := strings.Join(lines, "\n")
	if len(joined) > maxHandoverContextBytes {
		joined = tailUTF8(joined, maxHandoverContextBytes)
	}
	return joined
}

func truncateUTF8(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	cut := maxBytes
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return s[:cut] + "…"
}

func tailUTF8(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	start := len(s) - maxBytes
	for start < len(s) && !utf8.RuneStart(s[start]) {
		start++
	}
	return "…\n" + s[start:]
}
