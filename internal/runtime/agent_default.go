package runtime

import (
	"context"
	"log/slog"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// applyAgentDefault applies a remembered {model, thinking level} pair to a fresh session.
// A model that disappeared from the agent's catalogue invalidates the whole pair: pushing a stale
// model id would fail the launch, and applying only half the pair would silently change the user's
// intent. The session therefore keeps the agent's own defaults in that case.
func applyAgentDefault(ctx context.Context, sess Session, def AgentDefault) {
	if sess == nil {
		return
	}
	model := strings.TrimSpace(def.Model)
	if model == "" {
		return
	}
	cfg := sess.Config()
	if cfg == nil {
		return
	}
	if models := cfg.GetAvailableModels(); len(models) > 0 {
		found := false
		for _, m := range models {
			if strings.TrimSpace(m.GetId()) == model {
				found = true
				break
			}
		}
		if !found {
			return
		}
	}

	level := strings.TrimSpace(def.ThinkingLevel)
	modelMatches := strings.TrimSpace(cfg.GetModel()) == model
	if modelMatches && (level == "" || level == cfg.GetThinkingLevel()) {
		return
	}
	if level != "" {
		levels := cfg.GetAvailableThinkingLevels()
		for _, m := range cfg.GetAvailableModels() {
			if strings.TrimSpace(m.GetId()) == model && len(m.GetThinkingLevels()) > 0 {
				levels = m.GetThinkingLevels()
				break
			}
		}
		if len(levels) > 0 {
			level = clampThinkingLevel(level, levels)
		}
	}

	if modelMatches && level == cfg.GetThinkingLevel() {
		return
	}
	if _, err := sess.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId:     cfg.GetSessionId(),
		Model:         model,
		ThinkingLevel: level,
	}); err != nil {
		slog.Warn("[runtime] apply remembered agent default failed", "tool", sess.Tool(), "model", model, "error", err)
	}
}
