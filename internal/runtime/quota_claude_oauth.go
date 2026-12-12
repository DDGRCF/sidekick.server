package runtime

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Claude rotates its OAuth access token hourly. Reading usage therefore has to be able to refresh
// the pair and store it again, otherwise the CLI is left holding a refresh token the server has
// already spent.
type claudeTokenGrant struct {
	AccessToken  string `json:"access_token"`
	RefreshToken string `json:"refresh_token"`
	ExpiresIn    int64  `json:"expires_in"`
}

// refreshClaudeToken exchanges the stored refresh token and writes the rotated pair back to the
// credentials file so the CLI keeps working afterwards.
func refreshClaudeToken(ctx context.Context, refreshToken string) (*claudeTokenGrant, error) {
	if strings.TrimSpace(refreshToken) == "" {
		return nil, fmt.Errorf("claude refresh token missing")
	}
	payload, err := json.Marshal(map[string]string{
		"grant_type":    "refresh_token",
		"refresh_token": refreshToken,
		"client_id":     claudeClientID,
	})
	if err != nil {
		return nil, err
	}
	runCtx, cancel := context.WithTimeout(ctx, claudeQuotaTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(runCtx, http.MethodPost, claudeTokenURL, strings.NewReader(string(payload)))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "application/json")
	req.Header.Set("User-Agent", claudeCLIUserAgent)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer func() { _ = resp.Body.Close() }()
	raw, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("claude token refresh: HTTP %d", resp.StatusCode)
	}
	var grant claudeTokenGrant
	if json.Unmarshal(raw, &grant) != nil || grant.AccessToken == "" {
		return nil, fmt.Errorf("claude token refresh: empty grant")
	}
	if persistErr := persistClaudeTokens(&grant); persistErr != nil {
		return &grant, nil // the snapshot still works; the CLI may need to log in again
	}
	return &grant, nil
}

// persistClaudeTokens rewrites only the OAuth tokens inside ~/.claude/.credentials.json, keeping
// every other field the CLI stored. Writes are atomic so a concurrent CLI read never sees a
// truncated file.
func persistClaudeTokens(grant *claudeTokenGrant) error {
	path, err := claudeCredentialsPath()
	if err != nil {
		return err
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return err
	}
	var root map[string]any
	if json.Unmarshal(raw, &root) != nil {
		return fmt.Errorf("claude credentials are not an object")
	}
	oauth, ok := root["claudeAiOauth"].(map[string]any)
	if !ok {
		return fmt.Errorf("claude credentials missing claudeAiOauth")
	}
	oauth["accessToken"] = grant.AccessToken
	if grant.RefreshToken != "" {
		oauth["refreshToken"] = grant.RefreshToken
	}
	if grant.ExpiresIn > 0 {
		oauth["expiresAt"] = time.Now().Add(time.Duration(grant.ExpiresIn) * time.Second).UnixMilli()
	}
	updated, err := json.MarshalIndent(root, "", "  ")
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), ".credentials-*.tmp")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	defer func() { _ = os.Remove(tmpName) }()
	if _, err := tmp.Write(updated); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmpName, path)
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

	// The map iteration above is random; present windows in a stable 5h -> 1d -> 7d order.
	sort.SliceStable(info.Windows, func(i, j int) bool {
		return claudeWindowOrder(info.Windows[i].Label) < claudeWindowOrder(info.Windows[j].Label)
	})

	if len(info.Windows) == 0 && info.Plan == "" {
		return nil
	}
	return info
}

func claudeWindowOrder(label string) int {
	switch label {
	case "5h":
		return 0
	case "1d":
		return 1
	case "7d":
		return 2
	default:
		return 3
	}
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
