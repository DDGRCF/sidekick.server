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
	"github.com/pelletier/go-toml/v2"
)

// Devin exposes plan quota through its Connect endpoint
// `SeatManagementService/GetUserStatus`. The CLI never prints it outside the TUI, but the
// credentials it stores are enough to call the endpoint directly: no PTY, no scraping.
const (
	devinUsageTimeout = 12 * time.Second
	devinQuotaTTL     = 60 * time.Second
	devinUsagePath    = "/exa.seat_management_pb.SeatManagementService/GetUserStatus"
)

var devinQuotaCache quotaCache

type devinCredentials struct {
	APIKey       string `toml:"windsurf_api_key"`
	APIServerURL string `toml:"api_server_url"`
}

// flexInt64 accepts both 1796976000 and "1796976000": the Connect JSON encoding emits 64-bit
// integers as strings, while older builds send plain numbers.
type flexInt64 int64

func (f *flexInt64) UnmarshalJSON(raw []byte) error {
	trimmed := strings.Trim(strings.TrimSpace(string(raw)), `"`)
	if trimmed == "" || trimmed == "null" {
		*f = 0
		return nil
	}
	parsed, err := strconv.ParseInt(trimmed, 10, 64)
	if err != nil {
		asFloat, ferr := strconv.ParseFloat(trimmed, 64)
		if ferr != nil {
			return err
		}
		parsed = int64(asFloat)
	}
	*f = flexInt64(parsed)
	return nil
}

func (f flexInt64) Int64() int64 { return int64(f) }

type devinUserStatus struct {
	UserStatus struct {
		PlanStatus struct {
			DailyQuotaRemainingPercent  *float64  `json:"dailyQuotaRemainingPercent"`
			WeeklyQuotaRemainingPercent *float64  `json:"weeklyQuotaRemainingPercent"`
			DailyQuotaResetAtUnix       flexInt64 `json:"dailyQuotaResetAtUnix"`
			WeeklyQuotaResetAtUnix      flexInt64 `json:"weeklyQuotaResetAtUnix"`
			OverageBalanceMicros        flexInt64 `json:"overageBalanceMicros"`
			PlanInfo                    struct {
				PlanName        string `json:"planName"`
				TeamsTier       string `json:"teamsTier"`
				HideDailyQuota  bool   `json:"hideDailyQuota"`
				HideWeeklyQuota bool   `json:"hideWeeklyQuota"`
			} `json:"planInfo"`
		} `json:"planStatus"`
	} `json:"userStatus"`
}

func devinCredentialsPath() (string, error) {
	home, err := os.UserHomeDir()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, ".local", "share", "devin", "credentials.toml"), nil
}

func readDevinCredentials() (*devinCredentials, error) {
	path, err := devinCredentialsPath()
	if err != nil {
		return nil, err
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var creds devinCredentials
	if toml.Unmarshal(raw, &creds) != nil {
		return nil, fmt.Errorf("devin credentials are not parseable")
	}
	if strings.TrimSpace(creds.APIKey) == "" {
		return nil, fmt.Errorf("devin credentials missing windsurf_api_key")
	}
	return &creds, nil
}

func fetchDevinQuota(ctx context.Context) *sidekickv1.QuotaInfo {
	creds, err := readDevinCredentials()
	if err != nil {
		return nil
	}
	server := strings.TrimRight(strings.TrimSpace(creds.APIServerURL), "/")
	if server == "" {
		server = "https://server.codeium.com"
	}
	// The endpoint answers the Connect JSON protocol used by the IDE extensions; the api key
	// travels inside the metadata block rather than an Authorization header.
	body, err := json.Marshal(map[string]any{
		"metadata": map[string]any{
			"apiKey":           creds.APIKey,
			"ideName":          "windsurf",
			"ideVersion":       "3.10.67",
			"extensionName":    "windsurf",
			"extensionVersion": "3.10.67",
			"locale":           "zh-cn",
		},
	})
	if err != nil {
		return nil
	}
	runCtx, cancel := context.WithTimeout(ctx, devinUsageTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(runCtx, http.MethodPost, server+devinUsagePath, strings.NewReader(string(body)))
	if err != nil {
		return nil
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Connect-Protocol-Version", "1")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil
	}
	defer func() { _ = resp.Body.Close() }()
	if resp.StatusCode != http.StatusOK {
		return nil
	}
	// The payload embeds the whole model catalogue (~600 KiB); only planStatus matters.
	raw, err := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if err != nil {
		return nil
	}
	return parseDevinUserStatusJSON(raw, time.Now().UnixMilli())
}

func parseDevinUserStatusJSON(raw []byte, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var parsed devinUserStatus
	if len(raw) == 0 || json.Unmarshal(raw, &parsed) != nil {
		return nil
	}
	ps := parsed.UserStatus.PlanStatus
	info := &sidekickv1.QuotaInfo{UpdatedUnixMs: updatedUnixMs}
	info.Plan = strings.TrimSpace(ps.PlanInfo.PlanName)
	if info.Plan == "" {
		info.Plan = strings.TrimSpace(ps.PlanInfo.TeamsTier)
	}

	addWindow := func(label string, minutes uint64, remaining *float64, resetAt int64, hidden bool) {
		if hidden || remaining == nil {
			return
		}
		rem := *remaining
		if rem < 0 {
			rem = 0
		} else if rem > 100 {
			rem = 100
		}
		info.Windows = append(info.Windows, &sidekickv1.QuotaWindow{
			Label:           label,
			UsedPercent:     clampPercent(int32(100 - rem + 0.5)),
			WindowMinutes:   minutes,
			ResetsAtUnixSec: resetAt,
		})
	}
	addWindow("7d", 7*24*60, ps.WeeklyQuotaRemainingPercent, ps.WeeklyQuotaResetAtUnix.Int64(), ps.PlanInfo.HideWeeklyQuota)
	addWindow("1d", 24*60, ps.DailyQuotaRemainingPercent, ps.DailyQuotaResetAtUnix.Int64(), ps.PlanInfo.HideDailyQuota)

	if ps.OverageBalanceMicros != 0 {
		info.Summary = fmt.Sprintf("溢出余额 %.2f", float64(ps.OverageBalanceMicros.Int64())/1e6)
	}
	if info.Plan == "" && len(info.Windows) == 0 && info.Summary == "" {
		return nil
	}
	return info
}
