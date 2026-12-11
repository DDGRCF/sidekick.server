package runtime

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Grok exposes plan credits only over its ACP server: the TUI `/usage` command issues the
// JSON-RPC extension method `_x.ai/billing`. There is no CLI subcommand and no documented HTTP
// endpoint, so the quota snapshot is read by driving `grok agent stdio` for one request.
const (
	grokQuotaCmdTimeout        = 12 * time.Second
	grokQuotaFailureRetryAfter = 30 * time.Second
	grokQuotaTTL               = 60 * time.Second
)

type grokBillingPayload struct {
	SubscriptionTier string `json:"subscription_tier"`
	Config           *struct {
		CurrentPeriod *struct {
			Type  string `json:"type"`
			Start string `json:"start"`
			End   string `json:"end"`
		} `json:"currentPeriod"`
		OnDemandCap    quantity `json:"onDemandCap"`
		OnDemandUsed   quantity `json:"onDemandUsed"`
		PrepaidBalance quantity `json:"prepaidBalance"`
	} `json:"config"`
}

type quantity struct {
	Val float64 `json:"val"`
}

type acpQuotaCache struct {
	mu          sync.Mutex
	quota       *sidekickv1.QuotaInfo
	fetched     time.Time
	lastAttempt time.Time
	inFlight    bool
}

var grokQuotaCache acpQuotaCache

func grokBinaryPath() (string, error) {
	if resolved, err := ResolveToolBinary("grok"); err == nil && resolved != "" {
		return resolved, nil
	}
	// Grok installs itself under ~/.grok/bin and only puts that on PATH for interactive shells.
	if home, err := os.UserHomeDir(); err == nil {
		candidate := filepath.Join(home, ".grok", "bin", "grok")
		if info, statErr := os.Stat(candidate); statErr == nil && !info.IsDir() {
			return candidate, nil
		}
	}
	return "", fmt.Errorf("grok binary not found")
}

// fetchACPResult starts an ACP server, initializes it, calls one extension method, and returns
// the raw `result` object. The process is killed as soon as the reply arrives.
func fetchACPResult(ctx context.Context, bin string, args []string, method string) (json.RawMessage, error) {
	cmd := exec.CommandContext(ctx, bin, args...)
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	cmd.Stderr = nil
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	defer func() {
		runCatching := cmd.Process != nil
		if runCatching {
			_ = cmd.Process.Kill()
			_, _ = cmd.Process.Wait()
		}
	}()

	write := func(payload map[string]any) error {
		raw, mErr := json.Marshal(payload)
		if mErr != nil {
			return mErr
		}
		_, wErr := stdin.Write(append(raw, '\n'))
		return wErr
	}

	if err := write(map[string]any{
		"jsonrpc": "2.0",
		"id":      1,
		"method":  "initialize",
		"params": map[string]any{
			"protocolVersion":    1,
			"clientCapabilities": map[string]any{},
		},
	}); err != nil {
		return nil, err
	}

	reader := bufio.NewReaderSize(stdout, 1<<20)
	initDone := false
	for {
		line, readErr := reader.ReadBytes('\n')
		if readErr != nil {
			return nil, readErr
		}
		var envelope struct {
			ID     json.RawMessage `json:"id"`
			Result json.RawMessage `json:"result"`
			Error  *struct {
				Message string `json:"message"`
			} `json:"error"`
		}
		if json.Unmarshal(line, &envelope) != nil {
			continue
		}
		if !initDone {
			if string(envelope.ID) != "1" {
				continue // server notifications such as _x.ai/... arrive before the reply
			}
			if envelope.Error != nil {
				return nil, fmt.Errorf("acp initialize: %s", envelope.Error.Message)
			}
			initDone = true
			if err := write(map[string]any{
				"jsonrpc": "2.0",
				"id":      2,
				"method":  method,
				"params":  map[string]any{},
			}); err != nil {
				return nil, err
			}
			continue
		}
		if string(envelope.ID) != "2" {
			continue
		}
		if envelope.Error != nil {
			return nil, fmt.Errorf("acp %s: %s", method, envelope.Error.Message)
		}
		return envelope.Result, nil
	}
}

func parseGrokBillingJSON(raw json.RawMessage, updatedUnixMs int64) *sidekickv1.QuotaInfo {
	var parsed grokBillingPayload
	if len(raw) == 0 || json.Unmarshal(raw, &parsed) != nil {
		return nil
	}
	info := &sidekickv1.QuotaInfo{
		Plan:          strings.TrimSpace(parsed.SubscriptionTier),
		UpdatedUnixMs: updatedUnixMs,
	}
	var notes []string
	if parsed.Config != nil {
		period := parsed.Config.CurrentPeriod
		if period != nil {
			if strings.TrimSpace(period.End) != "" {
				if end, err := time.Parse(time.RFC3339, period.End); err == nil {
					info.Windows = append(info.Windows, &sidekickv1.QuotaWindow{
						Label:           "weekly",
						WindowMinutes:   7 * 24 * 60,
						ResetsAtUnixSec: end.Unix(),
						UsedPercent:     grokUsedPercent(parsed),
					})
				}
			}
			if start := strings.TrimSpace(period.Start); start != "" {
				if t, err := time.Parse(time.RFC3339, start); err == nil {
					notes = append(notes, "周期自 "+t.Format("01-02"))
				}
			}
		}
		if parsed.Config.PrepaidBalance.Val > 0 {
			notes = append(notes, fmt.Sprintf("预付 %.2f", parsed.Config.PrepaidBalance.Val))
		}
		if parsed.Config.OnDemandCap.Val > 0 {
			notes = append(notes, fmt.Sprintf("随用随付 %.2f/%.2f", parsed.Config.OnDemandUsed.Val, parsed.Config.OnDemandCap.Val))
		}
	}
	info.Summary = strings.Join(notes, " · ")
	if info.Plan == "" && len(info.Windows) == 0 && info.Summary == "" {
		return nil
	}
	return info
}

// grokUsedPercent reports on-demand spend against its cap; plan-included credits are not
// published by the endpoint, so an unknown cap stays at 0 rather than inventing a number.
func grokUsedPercent(parsed grokBillingPayload) int32 {
	if parsed.Config == nil || parsed.Config.OnDemandCap.Val <= 0 {
		return 0
	}
	ratio := parsed.Config.OnDemandUsed.Val / parsed.Config.OnDemandCap.Val
	return clampPercent(int32(ratio*100 + 0.5))
}

func fetchGrokQuota(ctx context.Context) *sidekickv1.QuotaInfo {
	bin, err := grokBinaryPath()
	if err != nil {
		return nil
	}
	runCtx, cancel := context.WithTimeout(ctx, grokQuotaCmdTimeout)
	defer cancel()
	raw, err := fetchACPResult(runCtx, bin, []string{"agent", "stdio"}, "_x.ai/billing")
	if err != nil || len(raw) == 0 {
		return nil
	}
	return parseGrokBillingJSON(raw, time.Now().UnixMilli())
}

// getCachedGrokQuotaOrWarmup returns the cached snapshot and, when it is missing or stale,
// refreshes it in the background so a caller never blocks on a 12 second ACP handshake.
func getCachedGrokQuotaOrWarmup(factory CommandFactory) *sidekickv1.QuotaInfo {
	grokQuotaCache.mu.Lock()
	cached := grokQuotaCache.quota
	fetched := grokQuotaCache.fetched
	var stale bool
	if cached == nil {
		stale = grokQuotaCache.lastAttempt.IsZero() ||
			time.Since(grokQuotaCache.lastAttempt) >= grokQuotaFailureRetryAfter
	} else {
		stale = fetched.IsZero() || time.Since(fetched) >= grokQuotaTTL
	}
	warm := stale && !grokQuotaCache.inFlight && factory == nil
	if warm {
		grokQuotaCache.inFlight = true
	}
	grokQuotaCache.mu.Unlock()

	if warm {
		go func() {
			defer func() {
				grokQuotaCache.mu.Lock()
				grokQuotaCache.inFlight = false
				grokQuotaCache.mu.Unlock()
			}()
			q := fetchGrokQuota(context.Background())
			grokQuotaCache.mu.Lock()
			grokQuotaCache.lastAttempt = time.Now()
			if q != nil {
				grokQuotaCache.quota = q
				grokQuotaCache.fetched = time.Now()
			}
			grokQuotaCache.mu.Unlock()
		}()
	}
	if cached == nil {
		return nil
	}
	return cached
}
