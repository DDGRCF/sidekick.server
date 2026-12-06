package history

import (
	"context"
	"path/filepath"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// OmpParser parses Oh My Pi (`omp`) tree-structured JSONL transcripts under ~/.omp/agent/sessions.
type OmpParser struct{}

// Provider returns "omp".
func (OmpParser) Provider() string { return "omp" }

// Roots returns OMP session directories (respecting OMP_SESSION_DIR).
func (OmpParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	if dir := envOr(cfg, "OMP_SESSION_DIR"); dir != "" {
		return []string{expandHome(dir)}
	}
	agentDir := expandHome("~/.omp/agent")
	return []string{filepath.Join(agentDir, "sessions")}
}

// List enumerates recent omp conversations under root using cached head/tail summaries.
func (p OmpParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	return listTreeJSONL(ctx, p.Provider(), root)
}

// Find locates the omp JSONL transcript for convID under root.
func (p OmpParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	return findTreeJSONL(ctx, p.Provider(), root, convID)
}

// Messages returns normalized messages on the flattened main chain.
func (OmpParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	return messagesTreeJSONL("omp", h, afterSeq, beforeSeq, limit)
}

// Watch watches the omp JSONL transcript for live updates.
func (OmpParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchTreeJSONL(ctx, "omp", h)
}
