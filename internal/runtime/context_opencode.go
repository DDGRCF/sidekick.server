package runtime

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/history"
)

// Cache only context limits. The model catalog is several MB and shared by all sessions.
var ocCatalog struct {
	sync.Mutex
	path     string
	modified time.Time
	windows  map[string]uint64
}

func openCodeWindow(provider, model string) uint64 {
	dir, err := os.UserCacheDir()
	if err != nil {
		return 0
	}
	path := filepath.Join(dir, "opencode", "models.json")
	info, err := os.Stat(path)
	if err != nil || info.Size() > 32<<20 {
		return 0
	}
	ocCatalog.Lock()
	defer ocCatalog.Unlock()
	if ocCatalog.path != path || !ocCatalog.modified.Equal(info.ModTime()) {
		var catalog map[string]struct {
			Models map[string]struct{ Limit struct{ Context uint64 } }
		}
		raw, err := os.ReadFile(path)
		if err != nil || json.Unmarshal(raw, &catalog) != nil {
			return 0
		}
		windows := make(map[string]uint64)
		for p, c := range catalog {
			for id, m := range c.Models {
				windows[p+"/"+id] = m.Limit.Context
			}
		}
		ocCatalog.windows, ocCatalog.path, ocCatalog.modified = windows, path, info.ModTime()
	}
	return ocCatalog.windows[provider+"/"+model]
}

// ReadOpenCodeContext returns the latest recorded model context usage for an OpenCode
// conversation, plus a short human label when one can be derived.
func ReadOpenCodeContext(ctx context.Context, path, conversation string) (string, *sidekickv1.ContextUsage) {
	ctx, cancel := context.WithTimeout(ctx, 750*time.Millisecond)
	defer cancel()
	provider, model, u := history.OpenCodeUsage(ctx, path, conversation)
	if u == nil {
		return "", nil
	}
	u.MaxTokens = openCodeWindow(provider, model)
	u.Percent = computeContextPercent(u.UsedTokens, u.MaxTokens)
	return provider + "/" + model, u
}

func (s *acpRPCSession) restoreOpenCodeUsage(ctx context.Context) {
	s.usageMu.Lock()
	before := s.ctxUsage
	s.usageMu.Unlock()
	if before.GetMaxTokens() > 0 && before.GetUsedTokens() > 0 {
		return
	}
	_, u := ReadOpenCodeContext(ctx, s.usagePath, s.currentSessionID())
	if u == nil {
		return
	}
	s.usageMu.Lock()
	defer s.usageMu.Unlock()
	if s.ctxUsage != before {
		return
	}
	if before.GetUsedTokens() > 0 {
		u.UsedTokens = before.UsedTokens
	}
	if before.GetMaxTokens() > 0 {
		u.MaxTokens = before.MaxTokens
	}
	u.Percent = computeContextPercent(u.UsedTokens, u.MaxTokens)
	s.ctxUsage = u
	s.setContextUsage(u)
}
