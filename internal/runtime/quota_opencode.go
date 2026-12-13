package runtime

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// OpenCode Go-family subscriptions (Go / Go Plus / Go Teams) report quota meters at
// GET https://opencode.ai/inference/go/v1/usage with the stored Go API key. The
// entitlement travels with the key: without an "opencode-go" credential (or with a
// Zen-only key) the endpoint answers 403 and we report no quota at all, so the app
// simply shows no quota row. The payload carries no tier name; Plan and window
// labels stay empty on purpose so the UI shows a generic quota with no plan split.
const (
	opencodeUsageTimeout = 12 * time.Second
	opencodeQuotaTTL     = 60 * time.Second
	opencodeUsageURL     = "https://opencode.ai/inference/go/v1/usage"
	// Cloudflare bot filtering rejects Go's default user agent (error 1010);
	// a browser UA passes.
	opencodeUsageUA = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
)

var opencodeQuotaCache quotaCache

func readOpenCodeGoKey() (string, error) {
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	dir := strings.TrimSpace(os.Getenv("OPENCODE_DATA"))
	if dir == "" {
		data := strings.TrimSpace(os.Getenv("XDG_DATA_HOME"))
		if data == "" {
			data = filepath.Join(home, ".local", "share")
		}
		dir = filepath.Join(data, "opencode")
	}
	raw, err := os.ReadFile(filepath.Join(dir, "auth.json"))
	if err != nil {
		return "", err
	}
	var auth map[string]struct {
		Key string `json:"key"`
	}
	if err := json.Unmarshal(raw, &auth); err != nil {
		return "", err
	}
	return strings.TrimSpace(auth["opencode-go"].Key), nil
}

func fetchOpenCodeQuota(ctx context.Context) *sidekickv1.QuotaInfo {
	key, err := readOpenCodeGoKey()
	if err != nil || key == "" {
		return nil
	}
	runCtx, cancel := context.WithTimeout(ctx, opencodeUsageTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(runCtx, http.MethodGet, opencodeUsageURL, nil)
	if err != nil {
		return nil
	}
	req.Header.Set("Authorization", "Bearer "+key)
	req.Header.Set("User-Agent", opencodeUsageUA)
	req.Header.Set("Accept", "application/json")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil
	}
	defer func() { _ = resp.Body.Close() }()
	if resp.StatusCode != http.StatusOK {
		return nil
	}
	raw, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil
	}
	return parseOpenCodeUsageJSON(raw, time.Now().UnixMilli())
}

type opencodeUsageWindow struct {
	Status   string  `json:"status"`
	Percent  float64 `json:"percent"`
	ResetsAt string  `json:"resetsAt"`
}

func parseOpenCodeUsageJSON(raw []byte, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var parsed struct {
		Usage struct {
			Rolling *opencodeUsageWindow `json:"rolling"`
			Weekly  *opencodeUsageWindow `json:"weekly"`
			Monthly *opencodeUsageWindow `json:"monthly"`
		} `json:"usage"`
	}
	if len(raw) == 0 || json.Unmarshal(raw, &parsed) != nil {
		return nil
	}
	info := &sidekickv1.QuotaInfo{UpdatedUnixMs: updatedUnixMs}
	add := func(w *opencodeUsageWindow, label string, minutes uint64) {
		if w == nil {
			return
		}
		var reset int64
		if t, err := time.Parse(time.RFC3339, w.ResetsAt); err == nil {
			reset = t.Unix()
		}
		info.Windows = append(info.Windows, &sidekickv1.QuotaWindow{
			Label:           label,
			UsedPercent:     clampPercent(int32(w.Percent + 0.5)),
			WindowMinutes:   minutes,
			ResetsAtUnixSec: reset,
		})
	}
	add(parsed.Usage.Rolling, "5h", 5*60)
	add(parsed.Usage.Weekly, "7d", 7*24*60)
	add(parsed.Usage.Monthly, "30d", 30*24*60)
	if len(info.Windows) == 0 {
		return nil
	}
	// Order by consumption, most exhausted first: the compact surfaces (start-session
	// list, session header) render only Windows[0], and a nearly-idle 5h meter must not
	// mask an exhausted monthly cap. Equal usage keeps the shorter window first.
	sort.SliceStable(info.Windows, func(i, j int) bool {
		return info.Windows[i].GetUsedPercent() > info.Windows[j].GetUsedPercent()
	})
	return info
}
