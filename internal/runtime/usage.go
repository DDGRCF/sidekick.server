package runtime

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

// UsageRefresher is an optional Session capability that refreshes live
// token/context usage and provider quota on demand (e.g. from GetSessionConfig).
type UsageRefresher interface {
	RefreshUsage(ctx context.Context)
}

// computeContextPercent returns a clamped [0..100] percentage or -1 when limit is unknown.
func computeContextPercent(used, limit uint64) int32 {
	if limit == 0 {
		return -1
	}
	pct := int32(math.Round(float64(used) * 100.0 / float64(limit)))
	if pct < 0 {
		return 0
	}
	if pct > 100 {
		return 100
	}
	return pct
}

// formatQuotaWindowLabel converts window duration minutes into a compact label ("5h", "7d", etc.).
func formatQuotaWindowLabel(windowMinutes uint64, fallback string) string {
	switch {
	case windowMinutes == 0:
		if fallback != "" {
			return fallback
		}
		return "窗口"
	case windowMinutes%(60*24) == 0:
		return fmt.Sprintf("%dd", windowMinutes/(60*24))
	case windowMinutes%60 == 0:
		return fmt.Sprintf("%dh", windowMinutes/60)
	default:
		return fmt.Sprintf("%dm", windowMinutes)
	}
}

// inferClaudeContextWindow provides a conservative fallback context window when
// Claude's stream-json result.modelUsage has not yet reported contextWindow.
func inferClaudeContextWindow(model string) uint64 {
	m := strings.ToLower(strings.TrimSpace(model))
	if m == "" {
		return 0
	}
	if strings.Contains(m, "[1m]") || strings.Contains(m, "1m") {
		return 1_000_000
	}
	if strings.Contains(m, "claude") || strings.Contains(m, "sonnet") || strings.Contains(m, "opus") || strings.Contains(m, "haiku") {
		return 200_000
	}
	return 0
}

func clampPercent(p int32) int32 {
	if p < 0 {
		return 0
	}
	if p > 100 {
		return 100
	}
	return p
}

func roundPercent(v float64) int32 {
	return clampPercent(int32(math.Round(v)))
}

// setContextUsage updates cfg.ContextUsage and emits a config_updated event if changed.
func (b *sessionBase) setContextUsage(u *sidekickv1.ContextUsage) {
	if u == nil {
		return
	}
	b.mu.Lock()
	if b.cfg == nil {
		b.mu.Unlock()
		return
	}
	if proto.Equal(b.cfg.ContextUsage, u) {
		b.mu.Unlock()
		return
	}
	b.cfg.ContextUsage = proto.Clone(u).(*sidekickv1.ContextUsage)
	b.emitConfigLocked()
	b.mu.Unlock()
}

// setQuota updates cfg.Quota, emits config_updated if changed, and notifies Manager's quota cache.
func (b *sessionBase) setQuota(q *sidekickv1.QuotaInfo) {
	if q == nil {
		return
	}
	cp := proto.Clone(q).(*sidekickv1.QuotaInfo)
	if cp.UpdatedUnixMs == 0 {
		cp.UpdatedUnixMs = time.Now().UnixMilli()
	}
	b.mu.Lock()
	cb := b.onQuota
	tool := b.tool
	if b.cfg != nil && !proto.Equal(b.cfg.Quota, cp) {
		b.cfg.Quota = proto.Clone(cp).(*sidekickv1.QuotaInfo)
		b.emitConfigLocked()
	}
	b.mu.Unlock()
	if cb != nil {
		cb(tool, cp)
	}
}

// RecordQuota stores the latest observed QuotaInfo for a canonical tool name.
func (m *Manager) RecordQuota(tool string, q *sidekickv1.QuotaInfo) {
	if m == nil || q == nil {
		return
	}
	canon := CanonicalTool(tool)
	if canon == "" {
		return
	}
	m.quotaMu.Lock()
	if m.quotas == nil {
		m.quotas = make(map[string]*sidekickv1.QuotaInfo)
	}
	m.quotas[canon] = proto.Clone(q).(*sidekickv1.QuotaInfo)
	m.quotaMu.Unlock()
}

// ToolQuotas returns a cloned snapshot of latest known provider quotas keyed by canonical tool name.
// When no live Codex session has reported rate limits yet, it performs a bounded, cached cold read
// from the newest local Codex rollout file so the phone can display Codex remaining quota even before
// opening a session.
func (m *Manager) ToolQuotas() map[string]*sidekickv1.QuotaInfo {
	out := make(map[string]*sidekickv1.QuotaInfo)
	if m == nil {
		return out
	}
	m.quotaMu.RLock()
	for k, v := range m.quotas {
		if v != nil {
			out[k] = proto.Clone(v).(*sidekickv1.QuotaInfo)
		}
	}
	m.quotaMu.RUnlock()

	if _, ok := out["codex"]; !ok {
		if cold := readLatestCodexRolloutQuotaCached(); cold != nil {
			out["codex"] = cold
		}
	}
	if _, ok := out["antigravity"]; !ok {
		if cached := getCachedAntigravityQuotaOrWarmup(m.cmdFactory); cached != nil {
			out["antigravity"] = cached
		}
	}
	if _, ok := out["omp"]; !ok {
		if cached := getCachedOmpQuotaOrWarmup(m.cmdFactory); cached != nil {
			out["omp"] = cached
		}
	}
	return out
}

var (
	coldCodexQuotaMu sync.Mutex
	coldCodexQuotaAt time.Time
	coldCodexQuota   *sidekickv1.QuotaInfo
)

func readLatestCodexRolloutQuotaCached() *sidekickv1.QuotaInfo {
	coldCodexQuotaMu.Lock()
	defer coldCodexQuotaMu.Unlock()
	if !coldCodexQuotaAt.IsZero() && time.Since(coldCodexQuotaAt) < 60*time.Second {
		if coldCodexQuota == nil {
			return nil
		}
		return proto.Clone(coldCodexQuota).(*sidekickv1.QuotaInfo)
	}
	coldCodexQuotaAt = time.Now()
	coldCodexQuota = readLatestCodexRolloutQuota()
	if coldCodexQuota == nil {
		return nil
	}
	return proto.Clone(coldCodexQuota).(*sidekickv1.QuotaInfo)
}

func readLatestCodexRolloutQuota() *sidekickv1.QuotaInfo {
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return nil
	}
	root := filepath.Join(home, ".codex", "sessions")
	if _, err := os.Stat(root); err != nil {
		return nil
	}
	// Find up to 3 most recently modified rollout files without scanning the whole filesystem.
	type fileEntry struct {
		path string
		mod  time.Time
	}
	var files []fileEntry
	_ = filepath.WalkDir(root, func(path string, d os.DirEntry, err error) error {
		if err != nil || d.IsDir() {
			return nil
		}
		if strings.HasSuffix(d.Name(), ".jsonl") {
			if info, iErr := d.Info(); iErr == nil {
				files = append(files, fileEntry{path: path, mod: info.ModTime()})
			}
		}
		return nil
	})
	if len(files) == 0 {
		return nil
	}
	sort.Slice(files, func(i, j int) bool { return files[i].mod.After(files[j].mod) })
	if len(files) > 3 {
		files = files[:3]
	}
	for _, fe := range files {
		if q := parseCodexRolloutRateLimits(fe.path, fe.mod.UnixMilli()); q != nil {
			return q
		}
	}
	return nil
}

func parseCodexRolloutRateLimits(path string, fallbackMs int64) *sidekickv1.QuotaInfo {
	f, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer func() { _ = f.Close() }()

	const maxTail = 128 * 1024
	if info, err := f.Stat(); err == nil && info.Size() > maxTail {
		_, _ = f.Seek(info.Size()-maxTail, io.SeekStart)
	}
	raw, err := io.ReadAll(f)
	if err != nil || len(raw) == 0 {
		return nil
	}
	lines := strings.Split(string(raw), "\n")
	for i := len(lines) - 1; i >= 0; i-- {
		line := strings.TrimSpace(lines[i])
		if line == "" || !strings.Contains(line, `"rate_limits"`) {
			continue
		}
		var row struct {
			Timestamp string `json:"timestamp"`
			Payload   struct {
				Type       string `json:"type"`
				RateLimits *struct {
					PlanType string `json:"plan_type"`
					Primary  *struct {
						UsedPercent   float64 `json:"used_percent"`
						WindowMinutes uint64  `json:"window_minutes"`
						ResetsAt      int64   `json:"resets_at"`
					} `json:"primary"`
					Secondary *struct {
						UsedPercent   float64 `json:"used_percent"`
						WindowMinutes uint64  `json:"window_minutes"`
						ResetsAt      int64   `json:"resets_at"`
					} `json:"secondary"`
					Credits *struct {
						HasCredits bool    `json:"has_credits"`
						Unlimited  bool    `json:"unlimited"`
						Balance    *string `json:"balance"`
					} `json:"credits"`
				} `json:"rate_limits"`
			} `json:"payload"`
		}
		if json.Unmarshal([]byte(line), &row) != nil || row.Payload.RateLimits == nil {
			continue
		}
		rl := row.Payload.RateLimits
		q := &sidekickv1.QuotaInfo{
			Plan:          strings.TrimSpace(rl.PlanType),
			UpdatedUnixMs: fallbackMs,
		}
		if t, tErr := time.Parse(time.RFC3339Nano, row.Timestamp); tErr == nil {
			q.UpdatedUnixMs = t.UnixMilli()
		}
		if rl.Primary != nil {
			q.Windows = append(q.Windows, &sidekickv1.QuotaWindow{
				Label:           formatQuotaWindowLabel(rl.Primary.WindowMinutes, "5h"),
				UsedPercent:     clampPercent(int32(math.Round(rl.Primary.UsedPercent))),
				WindowMinutes:   rl.Primary.WindowMinutes,
				ResetsAtUnixSec: rl.Primary.ResetsAt,
			})
		}
		if rl.Secondary != nil {
			q.Windows = append(q.Windows, &sidekickv1.QuotaWindow{
				Label:           formatQuotaWindowLabel(rl.Secondary.WindowMinutes, "7d"),
				UsedPercent:     clampPercent(int32(math.Round(rl.Secondary.UsedPercent))),
				WindowMinutes:   rl.Secondary.WindowMinutes,
				ResetsAtUnixSec: rl.Secondary.ResetsAt,
			})
		}
		if rl.Credits != nil {
			if rl.Credits.Unlimited {
				q.Summary = "Unlimited"
			} else if rl.Credits.HasCredits && rl.Credits.Balance != nil && strings.TrimSpace(*rl.Credits.Balance) != "" {
				q.Summary = strings.TrimSpace(*rl.Credits.Balance)
			}
		}
		if len(q.Windows) > 0 || q.Summary != "" {
			return q
		}
	}
	return nil
}

type agyQuotaCacheEntry struct {
	mu       sync.Mutex
	fetched  time.Time
	raw      []byte
	inFlight bool
}

var agyQuotaCache agyQuotaCacheEntry

func getCachedAntigravityQuotaOrWarmup(factory CommandFactory) *sidekickv1.QuotaInfo {
	agyQuotaCache.mu.Lock()
	raw := agyQuotaCache.raw
	fetched := agyQuotaCache.fetched
	stale := fetched.IsZero() || time.Since(fetched) >= 60*time.Second
	shouldWarmup := stale && !agyQuotaCache.inFlight && factory == nil
	if shouldWarmup {
		agyQuotaCache.inFlight = true
	}
	agyQuotaCache.mu.Unlock()

	if shouldWarmup {
		go func() {
			defer func() {
				agyQuotaCache.mu.Lock()
				agyQuotaCache.inFlight = false
				agyQuotaCache.mu.Unlock()
			}()
			if _, err := ResolveToolBinary("antigravity"); err != nil {
				agyQuotaCache.mu.Lock()
				agyQuotaCache.fetched = time.Now()
				agyQuotaCache.mu.Unlock()
				return
			}
			ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
			defer cancel()
			out, err := runAntigravityUsageCmd(ctx, nil, "")
			agyQuotaCache.mu.Lock()
			agyQuotaCache.fetched = time.Now()
			if err == nil && len(out) > 0 {
				agyQuotaCache.raw = out
			}
			agyQuotaCache.mu.Unlock()
		}()
	}

	if len(raw) == 0 {
		return nil
	}
	return parseAntigravityUsageJSON(raw, "", fetched.UnixMilli())
}

func fetchAntigravityQuota(ctx context.Context, factory CommandFactory, cwd, activeModel string, minTTL time.Duration) *sidekickv1.QuotaInfo {
	if factory == nil && minTTL > 0 {
		agyQuotaCache.mu.Lock()
		if len(agyQuotaCache.raw) > 0 && !agyQuotaCache.fetched.IsZero() && time.Since(agyQuotaCache.fetched) < minTTL {
			raw := agyQuotaCache.raw
			ts := agyQuotaCache.fetched.UnixMilli()
			agyQuotaCache.mu.Unlock()
			return parseAntigravityUsageJSON(raw, activeModel, ts)
		}
		agyQuotaCache.mu.Unlock()
	}

	runCtx, cancel := context.WithTimeout(ctx, 8*time.Second)
	defer cancel()
	out, err := runAntigravityUsageCmd(runCtx, factory, cwd)
	if err != nil || len(out) == 0 {
		if factory == nil {
			agyQuotaCache.mu.Lock()
			raw := agyQuotaCache.raw
			ts := agyQuotaCache.fetched.UnixMilli()
			agyQuotaCache.mu.Unlock()
			if len(raw) > 0 {
				return parseAntigravityUsageJSON(raw, activeModel, ts)
			}
		}
		return nil
	}

	now := time.Now()
	if factory == nil {
		agyQuotaCache.mu.Lock()
		agyQuotaCache.raw = out
		agyQuotaCache.fetched = now
		agyQuotaCache.mu.Unlock()
	}
	return parseAntigravityUsageJSON(out, activeModel, now.UnixMilli())
}

func runAntigravityUsageCmd(ctx context.Context, factory CommandFactory, cwd string) ([]byte, error) {
	args := []string{"usage", "--json"}
	var cmd *exec.Cmd
	var err error
	if factory != nil {
		cmd, err = factory(ctx, "agy", cwd, args, nil)
		if err != nil {
			return nil, err
		}
	} else {
		bin := "agy"
		if resolved, rerr := ResolveToolBinary("antigravity"); rerr == nil {
			bin = resolved
		}
		cmd = exec.CommandContext(ctx, bin, args...)
		if cwd != "" {
			cmd.Dir = cwd
		}
	}
	return cmd.Output()
}

func parseAntigravityUsageJSON(raw []byte, activeModel string, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var parsed struct {
		Status  string `json:"status"`
		Command *struct {
			Name string `json:"name"`
			Data *struct {
				Groups []struct {
					Name    string `json:"name"`
					Buckets []struct {
						ID                string  `json:"id"`
						Name              string  `json:"name"`
						Window            string  `json:"window"`
						RemainingFraction float64 `json:"remaining_fraction"`
						ResetTime         string  `json:"reset_time"`
					} `json:"buckets"`
				} `json:"groups"`
			} `json:"data"`
		} `json:"command"`
	}
	if json.Unmarshal(raw, &parsed) != nil || parsed.Command == nil || parsed.Command.Data == nil {
		return nil
	}

	type groupedWindows struct {
		isThirdParty bool
		windows      []*sidekickv1.QuotaWindow
	}
	var groups []groupedWindows
	for _, g := range parsed.Command.Data.Groups {
		gLow := strings.ToLower(strings.TrimSpace(g.Name))
		shortGroup := strings.TrimSpace(g.Name)
		isThirdParty := false
		switch {
		case strings.Contains(gLow, "gemini"):
			shortGroup = "Gemini"
		case strings.Contains(gLow, "claude") || strings.Contains(gLow, "gpt"):
			shortGroup = "Claude/GPT"
			isThirdParty = true
		}

		type bucketItem struct {
			order int
			win   *sidekickv1.QuotaWindow
		}
		var items []bucketItem
		for _, b := range g.Buckets {
			winLow := strings.ToLower(strings.TrimSpace(b.Window))
			nameLow := strings.ToLower(strings.TrimSpace(b.Name))
			var winLabel string
			var winMins uint64
			order := 2
			switch {
			case winLow == "5h" || strings.Contains(nameLow, "five hour") || strings.Contains(b.ID, "5h"):
				winLabel = "5h"
				winMins = 300
				order = 0
			case winLow == "weekly" || strings.Contains(nameLow, "weekly") || strings.Contains(b.ID, "weekly"):
				winLabel = "7d"
				winMins = 7 * 24 * 60
				order = 1
			default:
				winLabel = chooseNonEmpty(strings.TrimSpace(b.Window), strings.TrimSpace(b.Name))
			}

			rem := b.RemainingFraction
			if rem < 0 {
				rem = 0
			} else if rem > 1 {
				rem = 1
			}
			usedPct := clampPercent(int32(math.Round((1.0 - rem) * 100.0)))

			var resetsAt int64
			if ts := strings.TrimSpace(b.ResetTime); ts != "" {
				if t, err := time.Parse(time.RFC3339, ts); err == nil && t.Unix() > 0 {
					resetsAt = t.Unix()
				}
			}

			label := winLabel
			if shortGroup != "" {
				label = strings.TrimSpace(shortGroup + " " + winLabel)
			}
			items = append(items, bucketItem{
				order: order,
				win: &sidekickv1.QuotaWindow{
					Label:           label,
					UsedPercent:     usedPct,
					WindowMinutes:   winMins,
					ResetsAtUnixSec: resetsAt,
				},
			})
		}
		sort.SliceStable(items, func(i, j int) bool { return items[i].order < items[j].order })
		var wins []*sidekickv1.QuotaWindow
		for _, it := range items {
			wins = append(wins, it.win)
		}
		if len(wins) > 0 {
			groups = append(groups, groupedWindows{isThirdParty: isThirdParty, windows: wins})
		}
	}
	if len(groups) == 0 {
		return nil
	}

	modelLow := strings.ToLower(strings.TrimSpace(activeModel))
	preferThirdParty := strings.Contains(modelLow, "claude") || strings.Contains(modelLow, "gpt")
	sort.SliceStable(groups, func(i, j int) bool {
		if preferThirdParty {
			return groups[i].isThirdParty && !groups[j].isThirdParty
		}
		return !groups[i].isThirdParty && groups[j].isThirdParty
	})

	if updatedUnixMs == 0 {
		updatedUnixMs = time.Now().UnixMilli()
	}
	q := &sidekickv1.QuotaInfo{UpdatedUnixMs: updatedUnixMs}
	for _, g := range groups {
		q.Windows = append(q.Windows, g.windows...)
	}
	return q
}

var ompQuotaCache agyQuotaCacheEntry

func getCachedOmpQuotaOrWarmup(factory CommandFactory) *sidekickv1.QuotaInfo {
	ompQuotaCache.mu.Lock()
	raw := ompQuotaCache.raw
	fetched := ompQuotaCache.fetched
	stale := fetched.IsZero() || time.Since(fetched) >= 60*time.Second
	shouldWarmup := stale && !ompQuotaCache.inFlight && factory == nil
	if shouldWarmup {
		ompQuotaCache.inFlight = true
	}
	ompQuotaCache.mu.Unlock()

	if shouldWarmup {
		go func() {
			defer func() {
				ompQuotaCache.mu.Lock()
				ompQuotaCache.inFlight = false
				ompQuotaCache.mu.Unlock()
			}()
			if _, err := ResolveToolBinary("omp"); err != nil {
				ompQuotaCache.mu.Lock()
				ompQuotaCache.fetched = time.Now()
				ompQuotaCache.mu.Unlock()
				return
			}
			ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
			defer cancel()
			out, err := runOmpUsageCmd(ctx, nil, "")
			ompQuotaCache.mu.Lock()
			ompQuotaCache.fetched = time.Now()
			if err == nil && len(out) > 0 {
				ompQuotaCache.raw = out
			}
			ompQuotaCache.mu.Unlock()
		}()
	}

	if len(raw) == 0 {
		return nil
	}
	return parseOmpUsageJSON(raw, "", fetched.UnixMilli())
}

func fetchOmpQuota(ctx context.Context, factory CommandFactory, cwd, activeModel string, minTTL time.Duration) *sidekickv1.QuotaInfo {
	if factory == nil && minTTL > 0 {
		ompQuotaCache.mu.Lock()
		if len(ompQuotaCache.raw) > 0 && !ompQuotaCache.fetched.IsZero() && time.Since(ompQuotaCache.fetched) < minTTL {
			raw := ompQuotaCache.raw
			ts := ompQuotaCache.fetched.UnixMilli()
			ompQuotaCache.mu.Unlock()
			return parseOmpUsageJSON(raw, activeModel, ts)
		}
		ompQuotaCache.mu.Unlock()
	}

	runCtx, cancel := context.WithTimeout(ctx, 8*time.Second)
	defer cancel()
	out, err := runOmpUsageCmd(runCtx, factory, cwd)
	if err != nil || len(out) == 0 {
		if factory == nil {
			ompQuotaCache.mu.Lock()
			raw := ompQuotaCache.raw
			ts := ompQuotaCache.fetched.UnixMilli()
			ompQuotaCache.mu.Unlock()
			if len(raw) > 0 {
				return parseOmpUsageJSON(raw, activeModel, ts)
			}
		}
		return nil
	}

	now := time.Now()
	if factory == nil {
		ompQuotaCache.mu.Lock()
		ompQuotaCache.raw = out
		ompQuotaCache.fetched = now
		ompQuotaCache.mu.Unlock()
	}
	return parseOmpUsageJSON(out, activeModel, now.UnixMilli())
}

func runOmpUsageCmd(ctx context.Context, factory CommandFactory, cwd string) ([]byte, error) {
	args := []string{"usage", "--json"}
	var cmd *exec.Cmd
	var err error
	if factory != nil {
		cmd, err = factory(ctx, "omp", cwd, args, nil)
		if err != nil {
			return nil, err
		}
	} else {
		bin := "omp"
		if resolved, rerr := ResolveToolBinary("omp"); rerr == nil {
			bin = resolved
		}
		cmd = exec.CommandContext(ctx, bin, args...)
		if cwd != "" {
			cmd.Dir = cwd
		}
	}
	return cmd.Output()
}

func ompProviderLabel(provider string) string {
	p := strings.ToLower(strings.TrimSpace(provider))
	switch {
	case strings.Contains(p, "codex") || strings.Contains(p, "openai"):
		return "Codex"
	case strings.Contains(p, "anthropic") || strings.Contains(p, "claude"):
		return "Claude"
	case strings.Contains(p, "google") || strings.Contains(p, "gemini"):
		return "Gemini"
	case strings.Contains(p, "copilot"):
		return "Copilot"
	case p == "":
		return ""
	default:
		return strings.TrimSpace(provider)
	}
}

func parseOmpUsageJSON(raw []byte, activeModel string, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var parsed struct {
		GeneratedAt int64 `json:"generatedAt"`
		Reports     []struct {
			Provider  string `json:"provider"`
			FetchedAt int64  `json:"fetchedAt"`
			Limits    []struct {
				ID     string `json:"id"`
				Label  string `json:"label"`
				Window *struct {
					ID         string `json:"id"`
					Label      string `json:"label"`
					DurationMs int64  `json:"durationMs"`
					ResetsAt   int64  `json:"resetsAt"`
				} `json:"window"`
				Amount *struct {
					Used              float64  `json:"used"`
					Limit             float64  `json:"limit"`
					UsedFraction      *float64 `json:"usedFraction"`
					RemainingFraction *float64 `json:"remainingFraction"`
				} `json:"amount"`
			} `json:"limits"`
			Metadata *struct {
				PlanType string `json:"planType"`
			} `json:"metadata"`
		} `json:"reports"`
	}
	if json.Unmarshal(raw, &parsed) != nil || len(parsed.Reports) == 0 {
		return nil
	}

	activePrefix := ""
	if idx := strings.IndexByte(strings.TrimSpace(activeModel), '/'); idx > 0 {
		activePrefix = strings.ToLower(strings.TrimSpace(activeModel[:idx]))
	}
	activeLabel := strings.ToLower(ompProviderLabel(activePrefix))

	type reportGroup struct {
		preferred bool
		plan      string
		windows   []*sidekickv1.QuotaWindow
	}
	var groups []reportGroup
	latestTs := parsed.GeneratedAt

	for _, r := range parsed.Reports {
		if r.FetchedAt > latestTs {
			latestTs = r.FetchedAt
		}
		pref := ompProviderLabel(r.Provider)
		rProvLow := strings.ToLower(strings.TrimSpace(r.Provider))
		isPreferred := false
		if activePrefix != "" && rProvLow != "" {
			if rProvLow == activePrefix || (activeLabel != "" && strings.EqualFold(pref, activeLabel)) {
				isPreferred = true
			}
		}

		type winEntry struct {
			durationMs int64
			win        *sidekickv1.QuotaWindow
		}
		var entries []winEntry
		for _, l := range r.Limits {
			if l.Amount == nil {
				continue
			}
			var usedPct int32
			switch {
			case l.Amount.UsedFraction != nil:
				usedPct = roundPercent(*l.Amount.UsedFraction * 100.0)
			case l.Amount.RemainingFraction != nil:
				usedPct = roundPercent((1.0 - *l.Amount.RemainingFraction) * 100.0)
			case l.Amount.Limit > 0:
				usedPct = roundPercent(l.Amount.Used * 100.0 / l.Amount.Limit)
			default:
				usedPct = roundPercent(l.Amount.Used)
			}

			var durationMs, resetsAtSec int64
			var winShort string
			var winMins uint64
			if l.Window != nil {
				durationMs = l.Window.DurationMs
				if durationMs > 0 {
					winMins = uint64(durationMs / 60000)
				}
				if l.Window.ResetsAt > 0 {
					resetsAtSec = l.Window.ResetsAt / 1000
				}
				wid := strings.TrimSpace(l.Window.ID)
				if len(wid) > 0 && len(wid) <= 6 {
					winShort = wid
				} else if winMins > 0 {
					winShort = formatQuotaWindowLabel(winMins, strings.TrimSpace(l.Window.Label))
				} else {
					winShort = chooseNonEmpty(strings.TrimSpace(l.Window.Label), strings.TrimSpace(l.Label))
				}
			} else {
				winShort = strings.TrimSpace(l.Label)
			}

			label := strings.TrimSpace(pref + " " + winShort)
			if label == "" {
				label = "窗口"
			}
			entries = append(entries, winEntry{
				durationMs: durationMs,
				win: &sidekickv1.QuotaWindow{
					Label:           label,
					UsedPercent:     usedPct,
					WindowMinutes:   winMins,
					ResetsAtUnixSec: resetsAtSec,
				},
			})
		}
		sort.SliceStable(entries, func(i, j int) bool {
			return entries[i].durationMs < entries[j].durationMs
		})
		var wins []*sidekickv1.QuotaWindow
		for _, e := range entries {
			wins = append(wins, e.win)
		}
		if len(wins) == 0 {
			continue
		}
		plan := ""
		if r.Metadata != nil {
			plan = strings.TrimSpace(r.Metadata.PlanType)
		}
		groups = append(groups, reportGroup{preferred: isPreferred, plan: plan, windows: wins})
	}
	if len(groups) == 0 {
		return nil
	}

	sort.SliceStable(groups, func(i, j int) bool {
		return groups[i].preferred && !groups[j].preferred
	})
	if updatedUnixMs == 0 {
		updatedUnixMs = latestTs
	}
	if updatedUnixMs == 0 {
		updatedUnixMs = time.Now().UnixMilli()
	}
	q := &sidekickv1.QuotaInfo{
		Plan:          groups[0].plan,
		UpdatedUnixMs: updatedUnixMs,
	}
	for _, g := range groups {
		q.Windows = append(q.Windows, g.windows...)
	}
	return q
}
