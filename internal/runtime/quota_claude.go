package runtime

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Claude Code exposes plan usage over its own OAuth endpoint; `/usage` in the TUI is just a
// renderer for it. The access token lives in ~/.claude/.credentials.json and expires, so an
// expired token means "no snapshot" rather than a fabricated one.
const (
	claudeUsageURL     = "https://api.anthropic.com/api/oauth/usage"
	claudeQuotaTTL     = 90 * time.Second
	claudeQuotaTimeout = 10 * time.Second
)

var claudeQuotaCache acpQuotaCache

type claudeCredentials struct {
	OAuth struct {
		AccessToken      string `json:"accessToken"`
		ExpiresAt        int64  `json:"expiresAt"`
		SubscriptionType string `json:"subscriptionType"`
	} `json:"claudeAiOauth"`
}

func claudeCredentialsPath() (string, error) {
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".claude", ".credentials.json"), nil
}

func readClaudeCredentials() (*claudeCredentials, error) {
	path, err := claudeCredentialsPath()
	if err != nil {
		return nil, err
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var creds claudeCredentials
	if json.Unmarshal(raw, &creds) != nil || strings.TrimSpace(creds.OAuth.AccessToken) == "" {
		return nil, fmt.Errorf("claude credentials missing access token")
	}
	return &creds, nil
}

func fetchClaudeQuota(ctx context.Context) *sidekickv1.QuotaInfo {
	creds, err := readClaudeCredentials()
	if err != nil {
		return nil
	}
	if creds.OAuth.ExpiresAt > 0 && time.Now().UnixMilli() > creds.OAuth.ExpiresAt {
		return nil // expired: the CLI refreshes it on its next run
	}
	runCtx, cancel := context.WithTimeout(ctx, claudeQuotaTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(runCtx, http.MethodGet, claudeUsageURL, nil)
	if err != nil {
		return nil
	}
	req.Header.Set("Authorization", "Bearer "+creds.OAuth.AccessToken)
	req.Header.Set("anthropic-beta", "oauth-2025-04-20")
	req.Header.Set("anthropic-version", "2023-06-01")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil
	}
	defer func() { _ = resp.Body.Close() }()
	if resp.StatusCode != http.StatusOK {
		return nil
	}
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil
	}
	info := parseClaudeUsageJSON(body, time.Now().UnixMilli())
	if info != nil && info.Plan == "" {
		info.Plan = strings.TrimSpace(creds.OAuth.SubscriptionType)
	}
	return info
}

// parseClaudeUsageJSON accepts both shapes the endpoint has used: an object keyed by window
// ("five_hour", "seven_day", …) and a list of limit entries. Unknown shapes yield nil rather than
// guessed numbers.
func parseClaudeUsageJSON(raw []byte, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var root any
	if len(raw) == 0 || json.Unmarshal(raw, &root) != nil {
		return nil
	}
	info := &sidekickv1.QuotaInfo{UpdatedUnixMs: updatedUnixMs}

	appendWindow := func(label string, usedPercent int32, resetsAt int64) {
		if label == "" {
			return
		}
		win := &sidekickv1.QuotaWindow{Label: label, UsedPercent: clampPercent(usedPercent), ResetsAtUnixSec: resetsAt}
		switch label {
		case "5h":
			win.WindowMinutes = 300
		case "7d":
			win.WindowMinutes = 7 * 24 * 60
		case "1d":
			win.WindowMinutes = 24 * 60
		}
		info.Windows = append(info.Windows, win)
	}

	parseEntry := func(name string, entry map[string]any) {
		label := claudeWindowLabel(name)
		if label == "" {
			return
		}
		used, ok := claudeUsedPercent(entry)
		if !ok {
			return
		}
		resetsAt := int64(0)
		for _, key := range []string{"resets_at", "resetsAt", "reset_at", "reset"} {
			if v, present := entry[key]; present {
				resetsAt = claudeResetUnix(v)
				break
			}
		}
		appendWindow(label, used, resetsAt)
	}

	switch typed := root.(type) {
	case map[string]any:
		if plan, ok := typed["plan"].(string); ok {
			info.Plan = strings.TrimSpace(plan)
		}
		for key, value := range typed {
			switch entry := value.(type) {
			case map[string]any:
				parseEntry(key, entry)
			case []any:
				for _, item := range entry {
					if m, ok := item.(map[string]any); ok {
						name, _ := m["name"].(string)
						if name == "" {
							name, _ = m["kind"].(string)
						}
						if name == "" {
							name = key
						}
						parseEntry(name, m)
					}
				}
			}
		}
	case []any:
		for _, item := range typed {
			m, ok := item.(map[string]any)
			if !ok {
				continue
			}
			name, _ := m["name"].(string)
			if name == "" {
				name, _ = m["kind"].(string)
			}
			parseEntry(name, m)
		}
	}

	if len(info.Windows) == 0 && info.Plan == "" {
		return nil
	}
	return info
}

func claudeWindowLabel(name string) string {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "five_hour", "5h", "fivehour":
		return "5h"
	case "seven_day", "7d", "weekly", "seven_day_opus", "seven_day_sonnet":
		return "7d"
	case "daily", "1d", "24h":
		return "1d"
	default:
		return ""
	}
}

func claudeUsedPercent(entry map[string]any) (int32, bool) {
	for _, key := range []string{"utilization", "used_percent", "percent_used", "usedPercentage"} {
		if v, ok := entry[key]; ok {
			if f, okf := claudeFloat(v); okf {
				if f >= 0 && f <= 1 {
					f *= 100
				}
				return int32(f + 0.5), true
			}
		}
	}
	for _, key := range []string{"used_fraction", "utilization_fraction"} {
		if v, ok := entry[key]; ok {
			if f, okf := claudeFloat(v); okf {
				return int32(f*100 + 0.5), true
			}
		}
	}
	return 0, false
}

func claudeFloat(v any) (float64, bool) {
	switch typed := v.(type) {
	case float64:
		return typed, true
	case json.Number:
		f, err := typed.Float64()
		return f, err == nil
	case string:
		f, err := strconv.ParseFloat(strings.TrimSpace(typed), 64)
		return f, err == nil
	default:
		return 0, false
	}
}

func claudeResetUnix(v any) int64 {
	switch typed := v.(type) {
	case float64:
		return int64(typed)
	case string:
		trimmed := strings.TrimSpace(typed)
		if trimmed == "" {
			return 0
		}
		if t, err := time.Parse(time.RFC3339, trimmed); err == nil {
			return t.Unix()
		}
		if f, err := strconv.ParseFloat(trimmed, 64); err == nil {
			return int64(f)
		}
	}
	return 0
}

func getCachedClaudeQuotaOrWarmup(factory CommandFactory) *sidekickv1.QuotaInfo {
	claudeQuotaCache.mu.Lock()
	cached := claudeQuotaCache.quota
	fetched := claudeQuotaCache.fetched
	var stale bool
	if cached == nil {
		stale = claudeQuotaCache.lastAttempt.IsZero() ||
			time.Since(claudeQuotaCache.lastAttempt) >= grokQuotaFailureRetryAfter
	} else {
		stale = fetched.IsZero() || time.Since(fetched) >= claudeQuotaTTL
	}
	warm := stale && !claudeQuotaCache.inFlight && factory == nil
	if warm {
		claudeQuotaCache.inFlight = true
	}
	claudeQuotaCache.mu.Unlock()

	if warm {
		go func() {
			defer func() {
				claudeQuotaCache.mu.Lock()
				claudeQuotaCache.inFlight = false
				claudeQuotaCache.mu.Unlock()
			}()
			q := fetchClaudeQuota(context.Background())
			claudeQuotaCache.mu.Lock()
			claudeQuotaCache.lastAttempt = time.Now()
			if q != nil {
				claudeQuotaCache.quota = q
				claudeQuotaCache.fetched = time.Now()
			}
			claudeQuotaCache.mu.Unlock()
		}()
	}
	if cached == nil {
		return nil
	}
	return cached
}
