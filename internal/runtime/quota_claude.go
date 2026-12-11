package runtime

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// Claude Code exposes plan usage over its own OAuth endpoint; `/usage` in the TUI is just a
// renderer for it. The access token lives in ~/.claude/.credentials.json and expires, so an
// expired token means "no snapshot" rather than a fabricated one.
const (
	claudeUsageURL     = "https://api.anthropic.com/api/oauth/usage"
	claudeTokenURL     = "https://api.anthropic.com/v1/oauth/token"
	claudeClientID     = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"
	claudeCLIUserAgent = "claude-cli/2.1.339 (external, cli)"
	claudeQuotaTTL     = 90 * time.Second
	claudeQuotaTimeout = 10 * time.Second
)

var claudeQuotaCache quotaCache

type claudeCredentials struct {
	OAuth struct {
		AccessToken      string `json:"accessToken"`
		RefreshToken     string `json:"refreshToken"`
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
	token := creds.OAuth.AccessToken
	expired := creds.OAuth.ExpiresAt > 0 && time.Now().UnixMilli() > creds.OAuth.ExpiresAt
	if expired {
		// The token rotates hourly. Refresh it through the same endpoint the CLI uses and persist
		// the result, otherwise the CLI is left holding a refresh token the server already spent.
		refreshed, refreshErr := refreshClaudeToken(ctx, creds.OAuth.RefreshToken)
		if refreshErr != nil || refreshed == nil {
			return nil
		}
		token = refreshed.AccessToken
	}

	body, status := claudeUsageRequest(ctx, token)
	if status == http.StatusUnauthorized {
		refreshed, refreshErr := refreshClaudeToken(ctx, creds.OAuth.RefreshToken)
		if refreshErr != nil || refreshed == nil {
			return nil
		}
		body, status = claudeUsageRequest(ctx, refreshed.AccessToken)
	}
	if status != http.StatusOK {
		return nil
	}
	info := parseClaudeUsageJSON(body, time.Now().UnixMilli())
	if info != nil && info.Plan == "" {
		info.Plan = strings.TrimSpace(creds.OAuth.SubscriptionType)
	}
	return info
}

func claudeUsageRequest(ctx context.Context, token string) ([]byte, int) {
	runCtx, cancel := context.WithTimeout(ctx, claudeQuotaTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(runCtx, http.MethodGet, claudeUsageURL, nil)
	if err != nil {
		return nil, 0
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("anthropic-beta", "oauth-2025-04-20")
	req.Header.Set("anthropic-version", "2023-06-01")
	req.Header.Set("User-Agent", claudeCLIUserAgent)
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return nil, 0
	}
	defer func() { _ = resp.Body.Close() }()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil, resp.StatusCode
	}
	return body, resp.StatusCode
}
