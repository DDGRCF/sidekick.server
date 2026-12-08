package bridge

import (
	"context"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/runtime"
)

func (s *Service) validateAgentDefaultTool(deviceID, tool string) (string, error) {
	canonical := runtime.CanonicalTool(tool)
	if canonical == "" || !s.Cfg.ValidateTool(canonical) {
		s.auditAction(deviceID, "agent_default", "", 0, canonical, false, "tool not allowed")
		return "", newErr(sidekickv1.ErrorCode_ERROR_CODE_FORBIDDEN, "tool is not allowlisted", nil)
	}
	return canonical, nil
}

// GetAgentDefault returns the saved phone default. An absent entry is not an error: every tool has
// an implicit "follow the agent's own config" default.
func (s *Service) GetAgentDefault(_ context.Context, deviceID, rawTool string) (*sidekickv1.AgentDefaultResponse, error) {
	tool, err := s.validateAgentDefaultTool(deviceID, rawTool)
	if err != nil {
		return nil, err
	}
	d := s.agentDefaults.get(tool)
	if d == nil {
		d = &sidekickv1.AgentDefault{Tool: tool}
	}
	s.auditAction(deviceID, "get_agent_default", "", 0, tool, true, "")
	return &sidekickv1.AgentDefaultResponse{Default: d}, nil
}

// SetAgentDefault stores a phone-selected model/thinking pair for future fresh sessions.
func (s *Service) SetAgentDefault(_ context.Context, deviceID string, req *sidekickv1.SetAgentDefaultRequest) (*sidekickv1.AgentDefaultResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "set_agent_default request required", nil)
	}
	tool, err := s.validateAgentDefaultTool(deviceID, req.GetTool())
	if err != nil {
		return nil, err
	}
	model := strings.TrimSpace(req.GetModel())
	if model == "" {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "model required", nil)
	}
	d, err := s.agentDefaults.set(tool, model, req.GetThinkingLevel())
	if err != nil {
		s.auditAction(deviceID, "set_agent_default", "", 0, tool+":"+model, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
	}
	s.auditAction(deviceID, "set_agent_default", "", 0, tool+":"+model+":"+d.GetThinkingLevel(), true, "")
	return &sidekickv1.AgentDefaultResponse{Default: d}, nil
}

// ClearAgentDefault removes the saved pair so future sessions follow the agent config again.
func (s *Service) ClearAgentDefault(_ context.Context, deviceID string, req *sidekickv1.ClearAgentDefaultRequest) (*sidekickv1.AgentDefaultResponse, error) {
	if req == nil {
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INVALID_ARGUMENT, "clear_agent_default request required", nil)
	}
	tool, err := s.validateAgentDefaultTool(deviceID, req.GetTool())
	if err != nil {
		return nil, err
	}
	if err := s.agentDefaults.clear(tool); err != nil {
		s.auditAction(deviceID, "clear_agent_default", "", 0, tool, false, err.Error())
		return nil, newErr(sidekickv1.ErrorCode_ERROR_CODE_INTERNAL, err.Error(), err)
	}
	s.auditAction(deviceID, "clear_agent_default", "", 0, tool, true, "")
	return &sidekickv1.AgentDefaultResponse{Default: &sidekickv1.AgentDefault{Tool: tool}}, nil
}
