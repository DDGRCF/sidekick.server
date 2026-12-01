package history

import (
	"context"
	"encoding/base64"
	"fmt"
	"sort"
	"strconv"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Registry manages all supported structured-history parsers.
type Registry struct {
	parsers map[string]Parser
	cfgs    map[string]ToolCfg
}

// NewRegistry builds a Registry with codex, claude, pi, devin, and antigravity parsers.
func NewRegistry(cfgs map[string]ToolCfg) *Registry {
	parsers := map[string]Parser{
		"codex":       CodexParser{},
		"claude":      ClaudeParser{},
		"pi":          PiParser{},
		"devin":       DevinParser{},
		"antigravity": AntigravityParser{},
	}
	return &Registry{
		parsers: parsers,
		cfgs:    cfgs,
	}
}

func normalizeHistoryTool(tool string) string {
	if tool == "agy" {
		return "antigravity"
	}
	return tool
}

// SupportsStructured returns true if tool has a structured history parser.
func (r *Registry) SupportsStructured(tool string) bool {
	_, ok := r.parsers[normalizeHistoryTool(tool)]
	return ok
}

// Parser returns the parser for tool if supported.
func (r *Registry) Parser(tool string) (Parser, bool) {
	p, ok := r.parsers[normalizeHistoryTool(tool)]
	return p, ok
}

// ListHistory aggregates and sorts history entries across matching providers with cursor pagination.
func (r *Registry) ListHistory(ctx context.Context, tool, cwd string, limit uint32, pageToken string) ([]*sidekickv1.HistoryEntry, string, error) {
	tool = normalizeHistoryTool(tool)
	if limit == 0 {
		limit = 50
	}
	if limit > 200 {
		limit = 200
	}

	type providerTask struct {
		name string
		p    Parser
		cfg  ToolCfg
	}
	tasks := make([]providerTask, 0, len(r.parsers))
	for name, p := range r.parsers {
		if tool != "" && name != tool {
			continue
		}
		tasks = append(tasks, providerTask{name: name, p: p, cfg: r.cfgs[name]})
	}

	results := make([][]*sidekickv1.HistoryEntry, len(tasks))
	var wg sync.WaitGroup
	for idx, tk := range tasks {
		wg.Add(1)
		go func(i int, t providerTask) {
			defer wg.Done()
			var local []*sidekickv1.HistoryEntry
			for _, root := range t.p.Roots(t.cfg) {
				entries, err := t.p.List(ctx, root)
				if err != nil {
					continue
				}
				for _, e := range entries {
					if cwd != "" && e.Cwd != cwd {
						continue
					}
					local = append(local, e)
				}
			}
			results[i] = local
		}(idx, tk)
	}
	wg.Wait()

	var all []*sidekickv1.HistoryEntry
	for _, list := range results {
		all = append(all, list...)
	}

	sort.Slice(all, func(i, j int) bool {
		return all[i].UpdatedUnixMs > all[j].UpdatedUnixMs
	})

	offset := 0
	if pageToken != "" {
		if b, err := base64.RawURLEncoding.DecodeString(pageToken); err == nil {
			if n, err := strconv.Atoi(string(b)); err == nil && n >= 0 {
				offset = n
			}
		}
	}
	if offset >= len(all) {
		return nil, "", nil
	}
	end := offset + int(limit)
	var next string
	if end < len(all) {
		next = base64.RawURLEncoding.EncodeToString([]byte(strconv.Itoa(end)))
	} else {
		end = len(all)
	}
	return all[offset:end], next, nil
}

// Find locates convID for tool across configured roots.
func (r *Registry) Find(ctx context.Context, tool, convID string) (Handle, Parser, error) {
	tool = normalizeHistoryTool(tool)
	p, ok := r.parsers[tool]
	if !ok {
		return Handle{}, nil, fmt.Errorf("unsupported history tool %q", tool)
	}
	cfg := r.cfgs[tool]
	for _, root := range p.Roots(cfg) {
		h, err := p.Find(ctx, root, convID)
		if err == nil {
			return h, p, nil
		}
	}
	return Handle{}, nil, ErrNotFound
}

// GetMessages finds convID and returns messages after afterSeq.
func (r *Registry) GetMessages(ctx context.Context, tool, convID string, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	return r.GetMessagesBefore(ctx, tool, convID, afterSeq, 0, limit)
}

// GetMessagesBefore adds the backward cursor: beforeSeq > 0 returns the newest messages older
// than that seq, which is how a client backfills a long transcript page by page.
func (r *Registry) GetMessagesBefore(ctx context.Context, tool, convID string, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	h, p, err := r.Find(ctx, tool, convID)
	if err != nil {
		return nil, false, err
	}
	return p.Messages(ctx, h, afterSeq, beforeSeq, limit)
}
