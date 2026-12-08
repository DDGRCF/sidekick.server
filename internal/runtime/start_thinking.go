package runtime

import (
	"context"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// applyStartThinkingLevel aligns a freshly started session with the thinking effort it should run.
//
// Precedence is deliberate, and the width of each branch matters:
//
//  1. An explicit bridge override (`default_thinking_level` / `tool_thinking_levels`) wins. This is
//     the only case where the phone changes what the agent would have chosen on its own.
//  2. Otherwise the handshake's own report stands. Agents already honour their config files
//     (`~/.pi/agent/settings.json`, `~/.codex/config.toml`, ...), so re-deriving that value here
//     would only duplicate their precedence rules and produce a second source of truth.
//  3. The agent's config file is consulted *only* when the wire reported nothing while still
//     advertising levels, which is the ACP/Claude shape.
//
// Resumed sessions are never touched: replaying a transcript must not rewrite the settings it was
// recorded with.
func applyStartThinkingLevel(ctx context.Context, sess Session, spec StartSpec) {
	if sess == nil || strings.TrimSpace(spec.ResumeConvID) != "" {
		return
	}
	cfg := sess.Config()
	if cfg == nil {
		return
	}
	levels := cfg.GetAvailableThinkingLevels()
	if len(levels) == 0 {
		return
	}

	override := strings.TrimSpace(spec.DefaultThinkingLevel)
	current := strings.TrimSpace(cfg.GetThinkingLevel())
	if override == "" && current != "" {
		// The agent already picked a level from its own config; leave it alone.
		return
	}
	want := override
	if want == "" {
		want = lookupThinkingLevel(spec.Tool, spec.Cwd, "", cfg.GetModel())
	}
	if want == "" {
		return
	}

	target := clampThinkingLevel(want, levels)
	if target == "" || strings.EqualFold(target, current) {
		return
	}
	_, _ = sess.SetConfig(ctx, &sidekickv1.SetSessionConfigRequest{
		SessionId:     cfg.GetSessionId(),
		ThinkingLevel: target,
	})
}
