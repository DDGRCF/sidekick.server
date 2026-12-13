package bridge

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
	"github.com/DDGRCF/sidekick.server/internal/sid"
	"github.com/DDGRCF/sidekick.server/internal/state"
)

func (s *Service) controlPathForSession(sessionID string) string {
	if s == nil || s.StateDir == "" {
		return ""
	}
	recs, err := state.List(s.StateDir)
	if err != nil {
		return ""
	}
	for _, r := range recs {
		if r.Key == sessionID && r.Conversation != nil && r.Conversation.Data != nil {
			if p, ok := r.Conversation.Data["control"].(string); ok && p != "" {
				return p
			}
		}
	}
	return ""
}

func siblingControlFile(controlPath, suffix string) string {
	if strings.HasSuffix(controlPath, ".json") {
		return strings.TrimSuffix(controlPath, ".json") + suffix
	}
	return controlPath + suffix
}

// GetSessionConfig returns the live model/thinking/runtime-mode config for sessionID.
func (s *Service) GetSessionConfig(ctx context.Context, sessionID string) (*sidekickv1.SessionConfig, error) {
	if s.Runtime != nil {
		if rtSess := s.Runtime.Get(sessionID); rtSess != nil {
			if refresher, ok := rtSess.(runtime.UsageRefresher); ok {
				go refresher.RefreshUsage(context.Background())
			}
			return rtSess.Config(), nil
		}
	}
	// Legacy tmux/zellij fallback (e.g. Neovim-launched Pi reading sideband state snapshot).
	_, ms, err := s.findSessionBackend(ctx, sessionID)
	if err != nil {
		return nil, err
	}
	cfg := &sidekickv1.SessionConfig{
		SessionId:         sessionID,
		SupportsInterrupt: true,
	}
	convID := ""
	if rec, ok := state.Read(s.StateDir, sessionID); ok && rec.Conversation != nil {
		convID = rec.Conversation.ID
	}
	if ms.Tool == "pi" {
		if ctrl := s.controlPathForSession(sessionID); ctrl != "" {
			if raw, rErr := os.ReadFile(siblingControlFile(ctrl, ".state.json")); rErr == nil {
				var snap struct {
					Model                   string   `json:"model"`
					ThinkingLevel           string   `json:"thinkingLevel"`
					AvailableThinkingLevels []string `json:"availableThinkingLevels"`
					AvailableModels         []struct {
						ID             string   `json:"id"`
						Provider       string   `json:"provider"`
						Name           string   `json:"name"`
						Reasoning      bool     `json:"reasoning"`
						ThinkingLevels []string `json:"thinkingLevels"`
					} `json:"availableModels"`
				}
				if json.Unmarshal(raw, &snap) == nil {
					cfg.Model = snap.Model
					cfg.ThinkingLevel = snap.ThinkingLevel
					levels := snap.AvailableThinkingLevels
					if len(levels) == 0 {
						levels = []string{"off", "minimal", "low", "medium", "high"}
					}
					cfg.AvailableThinkingLevels = levels
					for _, m := range snap.AvailableModels {
						modelLevels := m.ThinkingLevels
						if len(modelLevels) == 0 {
							modelLevels = levels
						}
						isCurrent := m.ID == snap.Model
						if isCurrent && len(m.ThinkingLevels) > 0 {
							cfg.AvailableThinkingLevels = append([]string(nil), m.ThinkingLevels...)
						}
						cfg.AvailableModels = append(cfg.AvailableModels, &sidekickv1.ModelOption{
							Id:             m.ID,
							Provider:       m.Provider,
							Name:           m.Name,
							Reasoning:      m.Reasoning,
							ThinkingLevels: append([]string(nil), modelLevels...),
							Current:        isCurrent,
						})
					}
				}
			}
		}
	} else if ms.Tool != "shell" {
		if convID == "" {
			if sessions, lErr := s.ListSessions(ctx); lErr == nil {
				for _, sess := range sessions {
					if sess != nil && sess.GetId() == sessionID && sess.GetConversation() != nil {
						convID = sess.GetConversation().GetId()
						break
					}
				}
			}
		}
		if convID != "" {
			var snapModel, snapThinking string
			var snapCU *sidekickv1.ContextUsage
			if s.History != nil {
				if h, _, hErr := s.History.Find(ctx, ms.Tool, convID); hErr == nil && h.Path != "" {
					if ms.Tool == "opencode" {
						snapModel, snapCU = runtime.ReadOpenCodeContext(ctx, h.Path, convID)
					} else {
						snapModel, snapThinking, snapCU = runtime.ReadTranscriptSnapshotByPath(ms.Tool, h.Path)
					}
				}
			}
			if snapModel == "" && snapCU == nil && runtime.CanonicalTool(ms.Tool) == "antigravity" {
				snapModel, snapThinking, snapCU = runtime.ReadAntigravityTranscriptSnapshot(convID)
			}
			if snapModel == "" && s.History != nil {
				if tailMsgs, _, _, _, mErr := s.History.GetMessagesPage(ctx, ms.Tool, convID, 0, 0, 5); mErr == nil {
					for i := len(tailMsgs) - 1; i >= 0; i-- {
						if m := strings.TrimSpace(tailMsgs[i].GetModel()); m != "" {
							snapModel = m
							break
						}
					}
				}
			}
			if snapModel != "" {
				cfg.Model = snapModel
			}
			if snapThinking != "" {
				cfg.ThinkingLevel = snapThinking
			}
			if snapCU != nil {
				cfg.ContextUsage = snapCU
			}
		}
	}
	if s.Runtime != nil && cfg.Quota == nil {
		if q := s.Runtime.ToolQuotaForModel(ms.Tool, cfg.Model); q != nil {
			cfg.Quota = q
		}
	}
	return cfg, nil
}

// SetSessionConfig updates model, thinking level, or runtime mode on a running or idle session.
func (s *Service) SetSessionConfig(ctx context.Context, deviceID string, req *sidekickv1.SetSessionConfigRequest) (*sidekickv1.SessionConfig, error) {
	if req == nil || strings.TrimSpace(req.SessionId) == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id required", nil)
	}
	if s.Runtime != nil {
		if rtSess := s.Runtime.Get(req.SessionId); rtSess != nil {
			cfg, err := rtSess.SetConfig(ctx, req)
			if err != nil {
				s.auditAction(deviceID, "set_config", req.SessionId, 0, req.Model, false, err.Error())
				return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
			}
			s.auditAction(deviceID, "set_config", req.SessionId, 0, req.Model+":"+req.ThinkingLevel, true, "")
			return cfg, nil
		}
	}

	// Legacy tmux Pi fallback via sideband command file processed by pi-sidekick.ts.
	parsed, ok := sid.Parse(req.SessionId)
	if !ok {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "session not found", nil)
	}
	if parsed.Tool == "pi" {
		if ctrl := s.controlPathForSession(req.SessionId); ctrl != "" {
			cmdPath := siblingControlFile(ctrl, ".cmd.jsonl")
			_ = os.MkdirAll(filepath.Dir(cmdPath), 0o755)
			if f, err := os.OpenFile(cmdPath, os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0o600); err == nil {
				if req.Model != "" {
					b, _ := json.Marshal(map[string]any{
						"type":          "set_model",
						"model":         req.Model,
						"thinkingLevel": req.ThinkingLevel,
					})
					_, _ = f.Write(append(b, '\n'))
				} else if req.ThinkingLevel != "" {
					b, _ := json.Marshal(map[string]any{
						"type":  "set_thinking_level",
						"level": req.ThinkingLevel,
					})
					_, _ = f.Write(append(b, '\n'))
				}
				_ = f.Close()
				s.auditAction(deviceID, "set_config", req.SessionId, 0, req.Model+":"+req.ThinkingLevel, true, "")
				cfg, cfgErr := s.GetSessionConfig(ctx, req.SessionId)
				if cfgErr != nil || cfg == nil {
					return cfg, cfgErr
				}
				// Overlay the just-written command onto the sideband snapshot so the caller
				// never gets bounced back to the stale pre-command thinking level / model
				// before pi-sidekick.ts finishes processing .cmd.jsonl.
				if req.Model != "" {
					cfg.Model = req.Model
					for _, opt := range cfg.AvailableModels {
						opt.Current = opt.Id == req.Model
						if opt.Current && len(opt.ThinkingLevels) > 0 {
							cfg.AvailableThinkingLevels = append([]string(nil), opt.ThinkingLevels...)
						}
					}
				}
				if req.ThinkingLevel != "" {
					cfg.ThinkingLevel = req.ThinkingLevel
				}
				return cfg, nil
			}
		}
	}
	return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "session does not support native config switching", nil)
}

// RespondRuntimeRequest delivers a user approval decision or structured answer to the live runtime.
func (s *Service) RespondRuntimeRequest(ctx context.Context, deviceID string, req *sidekickv1.RespondRuntimeRequest) error {
	if req == nil || strings.TrimSpace(req.SessionId) == "" || strings.TrimSpace(req.RequestId) == "" {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id and request_id required", nil)
	}
	if s.Runtime == nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_UNSUPPORTED, "runtime unavailable", nil)
	}
	release, gateErr := s.reserveRPC(req.SessionId, false)
	if gateErr != nil {
		return gateErr
	}
	defer release()
	rtSess := s.Runtime.Get(req.SessionId)
	if rtSess == nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "rpc session not found", nil)
	}
	var pending *sidekickv1.RuntimeRequest
	for _, candidate := range rtSess.PendingRequests() {
		if candidate.RequestId == req.RequestId {
			pending = candidate
			break
		}
	}
	if pending == nil {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_NOT_FOUND, "runtime request no longer pending", nil)
	}
	if !req.Cancelled && pending.Kind == sidekickv1.RuntimeRequestKind_RUNTIME_REQUEST_KIND_APPROVAL {
		offered := false
		for _, opt := range pending.ApprovalOptions {
			if req.Decision != "" && opt.GetId() == req.Decision {
				offered = true
				break
			}
		}
		if !offered {
			return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "approval decision was not offered", nil)
		}
	}
	if err := rtSess.RespondRequest(ctx, req); err != nil {
		s.auditAction(deviceID, "respond_request", req.SessionId, 0, req.RequestId, false, err.Error())
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, err.Error(), err)
	}
	s.auditAction(deviceID, "respond_request", req.SessionId, 0, req.RequestId+":"+req.Decision, true, "")
	return nil
}

// InterruptTurn aborts an in-flight agent turn natively (or sends Ctrl-C on legacy tmux).
func (s *Service) InterruptTurn(ctx context.Context, deviceID, sessionID string) error {
	if strings.TrimSpace(sessionID) == "" {
		return newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "session_id required", nil)
	}
	if s.Runtime != nil {
		if rtSess := s.Runtime.Get(sessionID); rtSess != nil {
			if err := rtSess.Interrupt(ctx); err != nil && !errors.Is(err, context.Canceled) {
				s.auditAction(deviceID, "interrupt", sessionID, 0, "", false, err.Error())
				return newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
			}
			s.auditAction(deviceID, "interrupt", sessionID, 0, "", true, "")
			return nil
		}
	}
	return s.Keys(ctx, deviceID, sessionID, []sidekickv1.Key{sidekickv1.Key_KEY_CTRL_C})
}
