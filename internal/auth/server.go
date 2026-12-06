package auth

import (
	"context"
	"crypto/ed25519"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/url"
	"runtime/debug"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/adminui"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/logging"
	"github.com/DDGRCF/sidekick.server/internal/push"
	"github.com/DDGRCF/sidekick.server/internal/store"
	"github.com/gin-gonic/gin"
	"github.com/google/uuid"
	"github.com/pquerna/otp"
	"github.com/pquerna/otp/totp"
	"golang.org/x/crypto/bcrypt"
)

const (
	ctxUserKey   = "auth_user"
	ctxClaimsKey = "auth_claims"
)

// Server wires all relay HTTP endpoints, OAuth/TOTP/token logic, and device management.
type Server struct {
	Cfg             config.RelayConfig
	Store           *store.Store
	PrivKey         ed25519.PrivateKey
	HTTPClient      *http.Client
	GitHubWebURL    string
	GitHubAPIURL    string
	Limiter         *RateLimiter
	OnDeviceRevoked func(deviceID string)
	IsDeviceOnline  func(deviceID string) bool
	PushSender      *push.Sender
	WSHandler       gin.HandlerFunc

	totpMu       sync.Mutex
	lastTOTPStep map[string]int64
}

// NewServer constructs an auth Server using cfg and st.
func NewServer(cfg config.RelayConfig, st *store.Store, priv ed25519.PrivateKey) *Server {
	tr := &http.Transport{
		Proxy: http.ProxyFromEnvironment,
		DialContext: (&net.Dialer{
			Timeout:   4 * time.Second,
			KeepAlive: 30 * time.Second,
		}).DialContext,
		TLSHandshakeTimeout:   4 * time.Second,
		ResponseHeaderTimeout: 6 * time.Second,
		IdleConnTimeout:       30 * time.Second,
	}
	return &Server{
		Cfg:          cfg,
		Store:        st,
		PrivKey:      priv,
		HTTPClient:   &http.Client{Timeout: 8 * time.Second, Transport: tr},
		GitHubWebURL: "https://github.com",
		GitHubAPIURL: "https://api.github.com",
		Limiter:      NewRateLimiter(120, 40),
		lastTOTPStep: make(map[string]int64),
	}
}

// Router builds the Gin engine in release mode with logging, recovery, rate limiting, and routes.
func (s *Server) Router() *gin.Engine {
	gin.SetMode(gin.ReleaseMode)
	r := gin.New()
	_ = r.SetTrustedProxies([]string{
		"127.0.0.1/8",
		"::1/128",
		"10.0.0.0/8",
		"172.16.0.0/12",
		"192.168.0.0/16",
		"fc00::/7",
	})
	r.Use(requestIDMiddleware(), recoveryMiddleware(), s.slogMiddleware())

	authGroup := r.Group("/auth", s.rateLimitMiddleware())
	{
		authGroup.GET("/github/start", s.handleGitHubStart)
		authGroup.GET("/github/callback", s.handleGitHubCallback)
		authGroup.POST("/token/exchange", s.handleTokenExchange)
		authGroup.POST("/device/code", s.handleDeviceCode)
		authGroup.GET("/device/approve", s.handleDeviceApprovePage)
		authGroup.GET("/relay", s.handleRelayInfo)
		authGroup.POST("/dev/login", s.rateLimitMiddleware(), s.handleDevLogin)
		authGroup.POST("/device/approve", s.authn(), s.handleDeviceApprove)
		authGroup.POST("/device/token", s.handleDeviceToken)
		authGroup.POST("/totp/verify", s.handleTOTPVerify)
		authGroup.POST("/totp/enroll", s.handleTOTPEnroll)
		authGroup.POST("/totp/confirm", s.handleTOTPConfirm)
		authGroup.POST("/token/refresh", s.handleTokenRefresh)
		authGroup.POST("/logout", s.handleLogout)
	}

	devGroup := r.Group("/devices", s.authn())
	{
		devGroup.POST("", s.handleCreateDevice)
		devGroup.POST("/pair", s.handleCreateDevice)
		devGroup.GET("", s.handleListDevices)
		devGroup.POST("/enroll", s.rateLimitMiddleware(), s.handleEnrollCreate)
		devGroup.GET("/enroll/poll", s.handleEnrollPoll)
		devGroup.POST("/enroll/approve", s.rateLimitMiddleware(), s.handleEnrollApprove)
		devGroup.PUT("/:id/push", s.handleSetDevicePush)
		devGroup.DELETE("/:id/push", s.handleClearDevicePush)
		devGroup.POST("/:id/push/test", s.rateLimitMiddleware(), s.handleTestDevicePush)
		devGroup.DELETE("/:id", s.handleRevokeDevice)
	}

	admGroup := r.Group("/admin", s.authn(), s.adminOnly())
	{
		admGroup.GET("/users", s.handleAdminUsers)
		admGroup.GET("/audit", s.handleAdminAudit)
		admGroup.GET("/audit/stats", s.handleAdminAuditStats)
		admGroup.PATCH("/users/:id", s.handleAdminPatchUser)
	}

	// Embedded admin console (Next.js static export). The JSON API stays under
	// /admin/*, so the UI lives under its own /admin/ui subtree.
	adminUI := adminui.Handler()
	r.Any(adminui.BasePath+"/*filepath", gin.WrapH(adminUI))

	r.GET("/ws/device", s.authn(), func(c *gin.Context) {
		if s.WSHandler == nil {
			jsonErr(c, http.StatusNotImplemented, "not_implemented", "websocket router unavailable")
			return
		}
		s.WSHandler(c)
	})

	return r
}

func jsonErr(c *gin.Context, status int, code, msg string) {
	c.AbortWithStatusJSON(status, gin.H{
		"error": gin.H{
			"code":    code,
			"message": msg,
		},
	})
}

// requestIDKey is echoed back as X-Request-Id so a log line can be tied to a
// specific request by whoever reported the problem.
const requestIDKey = "request_id"

// requestIDMiddleware attaches a short request id, reusing the inbound header
// when the caller supplied one.
func requestIDMiddleware() gin.HandlerFunc {
	return func(c *gin.Context) {
		id := strings.TrimSpace(c.GetHeader("X-Request-Id"))
		if id == "" || len(id) > 64 {
			id = uuid.NewString()[:8]
		}
		c.Set(requestIDKey, id)
		c.Header("X-Request-Id", id)
		c.Next()
	}
}

// isQuietPath reports requests that are noise in an access log: the embedded
// console's hashed assets are fetched dozens of times per page load.
func isQuietPath(path string) bool {
	return strings.HasPrefix(path, adminui.BasePath+"/_next/") ||
		strings.HasPrefix(path, adminui.BasePath+"/favicon") ||
		strings.HasPrefix(path, adminui.BasePath+"/icon") ||
		strings.HasPrefix(path, adminui.BasePath+"/apple-icon")
}

func (s *Server) slogMiddleware() gin.HandlerFunc {
	return func(c *gin.Context) {
		start := time.Now()
		c.Next()

		status := c.Writer.Status()
		attrs := []any{
			"method", c.Request.Method,
			"path", logging.RedactQuery(c.Request.URL.Path, c.Request.URL.RawQuery),
			"status", status,
			"dur_ms", time.Since(start).Milliseconds(),
			"ip", c.ClientIP(),
			"rid", c.GetString(requestIDKey),
			"bytes", c.Writer.Size(),
		}
		if u, ok := c.Get(ctxUserKey); ok {
			if user, isUser := u.(store.User); isUser {
				attrs = append(attrs, "user", user.Login)
			}
		}
		if claims, ok := c.Get(ctxClaimsKey); ok {
			if cl, isClaims := claims.(*Claims); isClaims && cl != nil && cl.DeviceID != "" {
				attrs = append(attrs, "device", cl.DeviceID)
			}
		}
		if errs := c.Errors.String(); errs != "" {
			attrs = append(attrs, "err", strings.TrimSpace(errs))
		}

		switch {
		case status >= http.StatusInternalServerError:
			slog.Error("http", attrs...)
		case status >= http.StatusBadRequest:
			slog.Warn("http", attrs...)
		case isQuietPath(c.Request.URL.Path):
			slog.Debug("http", attrs...)
		default:
			slog.Info("http", attrs...)
		}
	}
}

// recoveryMiddleware logs panics through slog instead of gin's plain stderr dump.
func recoveryMiddleware() gin.HandlerFunc {
	return gin.CustomRecoveryWithWriter(nil, func(c *gin.Context, recovered any) {
		slog.Error("http panic",
			"method", c.Request.Method,
			"path", c.Request.URL.Path,
			"ip", c.ClientIP(),
			"rid", c.GetString(requestIDKey),
			"panic", fmt.Sprint(recovered),
			"stack", string(debug.Stack()),
		)
		jsonErr(c, http.StatusInternalServerError, "internal", "internal error")
	})
}

func (s *Server) rateLimitMiddleware() gin.HandlerFunc {
	return func(c *gin.Context) {
		if s.Limiter != nil && !s.Limiter.Allow("ip:"+c.ClientIP()) {
			jsonErr(c, http.StatusTooManyRequests, "rate_limited", "too many requests")
			return
		}
		c.Next()
	}
}

// authn validates Bearer JWT, verifies user is enabled, and if device_id is present checks device is not revoked.
func (s *Server) authn() gin.HandlerFunc {
	return func(c *gin.Context) {
		authz := c.GetHeader("Authorization")
		if !strings.HasPrefix(authz, "Bearer ") {
			jsonErr(c, http.StatusUnauthorized, "unauthorized", "missing bearer token")
			return
		}
		tok := strings.TrimSpace(strings.TrimPrefix(authz, "Bearer "))
		claims, err := VerifyAccessToken(s.PrivKey, tok)
		if err != nil {
			jsonErr(c, http.StatusUnauthorized, "unauthorized", "invalid or expired token")
			return
		}
		ctx := c.Request.Context()
		user, err := s.Store.GetUserByID(ctx, claims.Subject)
		if err != nil {
			jsonErr(c, http.StatusUnauthorized, "unauthorized", "user not found")
			return
		}
		if user.DisabledAt != nil {
			jsonErr(c, http.StatusForbidden, "account_disabled", "account is disabled")
			return
		}
		if claims.DeviceID != "" {
			dev, err := s.Store.GetDevice(ctx, claims.DeviceID)
			if err != nil || dev.RevokedAt != nil || dev.UserID != user.ID {
				jsonErr(c, http.StatusUnauthorized, "device_revoked", "device revoked or invalid")
				return
			}
		}
		c.Set(ctxUserKey, user)
		c.Set(ctxClaimsKey, claims)
		c.Next()
	}
}

func (s *Server) adminOnly() gin.HandlerFunc {
	return func(c *gin.Context) {
		u := c.MustGet(ctxUserKey).(store.User)
		if !slices.Contains(s.Cfg.AdminLogins, u.Login) {
			jsonErr(c, http.StatusForbidden, "forbidden", "admin privilege required")
			return
		}
		c.Next()
	}
}

func (s *Server) allowedRedirectURI(uri string) bool {
	if uri == "" {
		return true
	}
	if uri == "sidekick://auth/callback" {
		return true
	}
	if strings.HasPrefix(uri, "sidekick://") {
		_, err := url.Parse(uri)
		return err == nil
	}
	pub := strings.TrimRight(s.Cfg.PublicURL, "/")
	if pub == "" {
		return false
	}
	if _, err := url.Parse(uri); err != nil {
		return false
	}
	if uri == pub+"/auth/github/callback" {
		return true
	}
	// The browser-based admin console and device-approve page receive their one-time code by redirect.
	return uri == pub+"/auth/device/approve" || strings.HasPrefix(uri, pub+adminui.BasePath+"/")
}

// isBrowserRedirect reports whether uri is a browser page that expects a
// login code in its query string rather than a JSON token response.
func (s *Server) isBrowserRedirect(uri string) bool {
	pub := strings.TrimRight(s.Cfg.PublicURL, "/")
	return pub != "" && (uri == pub+"/auth/device/approve" || strings.HasPrefix(uri, pub+adminui.BasePath+"/"))
}

func (s *Server) handleGitHubStart(c *gin.Context) {
	redirectURI := c.Query("redirect_uri")
	if !s.allowedRedirectURI(redirectURI) {
		jsonErr(c, http.StatusBadRequest, "invalid_redirect_uri", "redirect_uri not allowlisted")
		return
	}
	if redirectURI == "" {
		redirectURI = strings.TrimRight(s.Cfg.PublicURL, "/") + "/auth/github/callback"
	}
	stateTok, _, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate state")
		return
	}
	if err := s.Store.CreateOAuthState(c.Request.Context(), stateTok, redirectURI, time.Now().Add(5*time.Minute).UnixMilli()); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to persist state")
		return
	}

	callbackURL := strings.TrimRight(s.Cfg.PublicURL, "/") + "/auth/github/callback"
	q := url.Values{}
	q.Set("client_id", s.Cfg.GHClientID)
	q.Set("redirect_uri", callbackURL)
	q.Set("state", stateTok)
	q.Set("scope", "read:user")
	target := strings.TrimRight(s.GitHubWebURL, "/") + "/login/oauth/authorize?" + q.Encode()
	c.Redirect(http.StatusFound, target)
}

func (s *Server) handleGitHubCallback(c *gin.Context) {
	code := c.Query("code")
	stateTok := c.Query("state")
	if code == "" || stateTok == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "missing code or state")
		return
	}
	ctx := c.Request.Context()
	redirectURI, err := s.Store.ConsumeOAuthState(ctx, stateTok)
	if err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_state", "oauth state invalid or expired")
		return
	}

	ghUser, err := s.exchangeGitHubCode(ctx, code)
	if err != nil {
		slog.Warn("github oauth exchange failed", "err", err)
		jsonErr(c, http.StatusBadGateway, "oauth_failed", "github oauth exchange failed")
		return
	}

	if len(s.Cfg.GHAllowedLogins) > 0 && !slices.Contains(s.Cfg.GHAllowedLogins, ghUser.Login) {
		_ = s.Store.AddAuditEvent(ctx, "", "", "login_denied", ghUser.Login, c.ClientIP())
		jsonErr(c, http.StatusForbidden, "login_denied", "github user not allowlisted")
		return
	}

	user, err := s.Store.UpsertGitHubUser(ctx, uuid.NewString(), ghUser.ID, ghUser.Login, ghUser.Name, ghUser.AvatarURL)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to upsert user")
		return
	}
	if user.DisabledAt != nil {
		jsonErr(c, http.StatusForbidden, "account_disabled", "account is disabled")
		return
	}

	// Custom scheme mobile redirect and the browser admin console both receive a
	// short-lived one-time auth_code instead of a JSON token payload.
	if strings.HasPrefix(redirectURI, "sidekick://") || s.isBrowserRedirect(redirectURI) {
		appCode, _, err := GenerateOpaqueToken()
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate auth code")
			return
		}
		if err := s.Store.CreateAuthCode(ctx, appCode, user.ID, time.Now().Add(2*time.Minute).UnixMilli()); err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to save auth code")
			return
		}
		_ = s.Store.AddAuditEvent(ctx, user.ID, "", "login_oauth", user.Login, c.ClientIP())
		u, err := url.Parse(redirectURI)
		if err != nil {
			jsonErr(c, http.StatusBadRequest, "invalid_redirect_uri", "invalid redirect_uri")
			return
		}
		q := u.Query()
		q.Set("code", appCode)
		u.RawQuery = q.Encode()
		c.Redirect(http.StatusFound, u.String())
		return
	}

	_ = s.Store.AddAuditEvent(ctx, user.ID, "", "login_oauth", user.Login, c.ClientIP())
	s.respondLoginResult(c, user, "")
}

type ghUserResp struct {
	ID        int64  `json:"id"`
	Login     string `json:"login"`
	Name      string `json:"name"`
	AvatarURL string `json:"avatar_url"`
}

func (s *Server) doGitHubRequest(ctx context.Context, buildReq func(context.Context) (*http.Request, error)) (*http.Response, error) {
	const maxAttempts = 4
	var lastErr error
	for attempt := 0; attempt < maxAttempts; attempt++ {
		if attempt > 0 {
			timer := time.NewTimer(250 * time.Millisecond)
			select {
			case <-ctx.Done():
				timer.Stop()
				return nil, ctx.Err()
			case <-timer.C:
			}
		}
		req, err := buildReq(ctx)
		if err != nil {
			return nil, err
		}
		resp, err := s.HTTPClient.Do(req)
		if err == nil {
			return resp, nil
		}
		lastErr = err
		if ctx.Err() != nil {
			return nil, err
		}
	}
	return nil, lastErr
}

func (s *Server) exchangeGitHubCode(ctx context.Context, code string) (ghUserResp, error) {
	form := url.Values{}
	form.Set("client_id", s.Cfg.GHClientID)
	form.Set("client_secret", s.Cfg.GHClientSecret)
	form.Set("code", code)
	encodedForm := form.Encode()

	tokenURL := strings.TrimRight(s.GitHubWebURL, "/") + "/login/oauth/access_token"
	resp, err := s.doGitHubRequest(ctx, func(reqCtx context.Context) (*http.Request, error) {
		req, err := http.NewRequestWithContext(reqCtx, http.MethodPost, tokenURL, strings.NewReader(encodedForm))
		if err != nil {
			return nil, err
		}
		req.Header.Set("Accept", "application/json")
		req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		return req, nil
	})
	if err != nil {
		return ghUserResp{}, err
	}
	defer func() {
		_ = resp.Body.Close()
	}()
	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil || resp.StatusCode != http.StatusOK {
		return ghUserResp{}, fmt.Errorf("github token status %d", resp.StatusCode)
	}
	var tok struct {
		AccessToken string `json:"access_token"`
		Error       string `json:"error"`
	}
	if err := json.Unmarshal(body, &tok); err != nil || tok.AccessToken == "" {
		return ghUserResp{}, fmt.Errorf("missing access_token: %s", tok.Error)
	}

	userURL := strings.TrimRight(s.GitHubAPIURL, "/") + "/user"
	uresp, err := s.doGitHubRequest(ctx, func(reqCtx context.Context) (*http.Request, error) {
		userReq, err := http.NewRequestWithContext(reqCtx, http.MethodGet, userURL, nil)
		if err != nil {
			return nil, err
		}
		userReq.Header.Set("Authorization", "Bearer "+tok.AccessToken)
		userReq.Header.Set("Accept", "application/json")
		return userReq, nil
	})
	if err != nil {
		return ghUserResp{}, err
	}
	defer func() {
		_ = uresp.Body.Close()
	}()
	ubody, err := io.ReadAll(io.LimitReader(uresp.Body, 1<<20))
	if err != nil || uresp.StatusCode != http.StatusOK {
		return ghUserResp{}, fmt.Errorf("github user status %d", uresp.StatusCode)
	}
	var ghUser ghUserResp
	if err := json.Unmarshal(ubody, &ghUser); err != nil || ghUser.ID == 0 || ghUser.Login == "" {
		return ghUserResp{}, errors.New("invalid github user response")
	}
	return ghUser, nil
}

func (s *Server) handleTokenExchange(c *gin.Context) {
	var body struct {
		Code string `json:"code"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.Code == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "code required")
		return
	}
	ctx := c.Request.Context()
	userID, err := s.Store.ConsumeAuthCode(ctx, body.Code)
	if err != nil {
		jsonErr(c, http.StatusUnauthorized, "invalid_code", "auth code invalid or expired")
		return
	}
	user, err := s.Store.GetUserByID(ctx, userID)
	if err != nil {
		jsonErr(c, http.StatusUnauthorized, "unauthorized", "user not found")
		return
	}
	if user.DisabledAt != nil {
		jsonErr(c, http.StatusForbidden, "account_disabled", "account is disabled")
		return
	}
	s.respondLoginResult(c, user, "")
}

func (s *Server) respondLoginResult(c *gin.Context, user store.User, deviceID string) {
	ctx := c.Request.Context()
	if user.TOTPEnabled || s.Cfg.RequireTOTP {
		ticket, _, err := GenerateOpaqueToken()
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to issue mfa ticket")
			return
		}
		if err := s.Store.CreateMFATicket(ctx, ticket, user.ID, time.Now().Add(5*time.Minute).UnixMilli()); err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to save mfa ticket")
			return
		}
		c.JSON(http.StatusAccepted, gin.H{
			"mfa_required":  true,
			"mfa_ticket":    ticket,
			"totp_enrolled": user.TOTPEnabled,
		})
		return
	}

	s.issueTokenPair(c, user.ID, deviceID)
}

func (s *Server) issueTokenPair(c *gin.Context, userID, deviceID string) {
	accessTTL, err := s.Cfg.AccessDuration()
	if err != nil {
		accessTTL = 15 * time.Minute
	}
	refreshTTL, err := s.Cfg.RefreshDuration()
	if err != nil {
		refreshTTL = 720 * time.Hour
	}
	access, expMs, err := IssueAccessToken(s.PrivKey, userID, deviceID, accessTTL)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to issue access token")
		return
	}
	rawRefresh, hashRefresh, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate refresh token")
		return
	}
	if err := s.Store.CreateRefreshToken(
		c.Request.Context(),
		uuid.NewString(),
		userID,
		uuid.NewString(),
		hashRefresh,
		deviceID,
		time.Now().Add(refreshTTL).UnixMilli(),
	); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to store refresh token")
		return
	}
	c.JSON(http.StatusOK, gin.H{
		"access_token":  access,
		"refresh_token": rawRefresh,
		"expires_at_ms": expMs,
		"user_id":       userID,
		"device_id":     deviceID,
	})
}

func (s *Server) handleDeviceCode(c *gin.Context) {
	dc, _, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate device_code")
		return
	}
	uc, err := RandomCode(8, "ABCDEFGHJKLMNPQRSTUVWXYZ23456789")
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate user_code")
		return
	}
	const ttl = 10 * time.Minute
	const intervalS = 5
	if err := s.Store.CreateDeviceCode(c.Request.Context(), dc, uc, intervalS, time.Now().Add(ttl).UnixMilli()); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to save device_code")
		return
	}
	c.JSON(http.StatusOK, gin.H{
		"device_code":      dc,
		"user_code":        uc,
		"verification_uri": strings.TrimRight(s.Cfg.PublicURL, "/") + "/auth/device/approve",
		"expires_in":       int(ttl.Seconds()),
		"interval":         intervalS,
	})
}

// handleRelayInfo exposes the two facts the login screen needs before anyone
// is authenticated: which instance this is, and whether it enforces TOTP.
// Both are already public (the URL is where the caller landed).
func (s *Server) handleRelayInfo(c *gin.Context) {
	c.JSON(http.StatusOK, gin.H{
		"public_url":   strings.TrimRight(s.Cfg.PublicURL, "/"),
		"require_totp": s.Cfg.RequireTOTP,
		"dev_login":    s.devLoginAvailable(c.ClientIP(), c.Request.RemoteAddr),
	})
}

// devLoginAvailable reports whether the password-less path may be used at all.
// Two independent conditions: the operator opted in, and the caller is on the
// loopback interface. c.ClientIP() honours proxy headers, so the raw socket
// address is checked as well — otherwise a spoofed X-Forwarded-For: 127.0.0.1
// would be enough to walk in.
func (s *Server) devLoginAvailable(clientIP, remoteAddr string) bool {
	if !s.Cfg.DevLogin {
		return false
	}
	host := remoteAddr
	if h, _, err := net.SplitHostPort(remoteAddr); err == nil {
		host = h
	}
	ip := net.ParseIP(strings.Trim(host, "[]"))
	if ip == nil || !ip.IsLoopback() {
		return false
	}
	return net.ParseIP(clientIP) == nil || net.ParseIP(clientIP).IsLoopback()
}

// hasProxyHeaders reports whether the request arrived through a reverse proxy.
// Caddy/nginx rewrite the socket to loopback and derive the client IP from a
// header the caller can set, which would turn the loopback check into a
// formality, so any proxied request is refused outright.
func hasProxyHeaders(c *gin.Context) bool {
	for _, h := range []string{"X-Forwarded-For", "X-Real-Ip", "Forwarded", "X-Forwarded-Host"} {
		if c.GetHeader(h) != "" {
			return true
		}
	}
	return false
}

// handleDevLogin mints an admin session without OAuth. Development only: opt in
// with `dev_login = true` in relay.toml (or RELAY_DEV_LOGIN=1) and call from the
// relay host itself.
func (s *Server) handleDevLogin(c *gin.Context) {
	if hasProxyHeaders(c) {
		jsonErr(c, http.StatusForbidden, "dev_login_proxied",
			"dev login must reach the relay directly, not through a reverse proxy")
		return
	}
	if !s.devLoginAvailable(c.ClientIP(), c.Request.RemoteAddr) {
		jsonErr(c, http.StatusForbidden, "dev_login_disabled", "dev login is disabled or not a loopback client")
		return
	}
	login := "dev"
	if len(s.Cfg.AdminLogins) > 0 {
		login = s.Cfg.AdminLogins[0]
	}
	user, err := s.Store.UpsertGitHubUser(c.Request.Context(), uuid.NewString(), 0, login, login, "")
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to upsert dev user")
		return
	}
	_ = s.Store.AddAuditEvent(c.Request.Context(), user.ID, "", "dev_login", login, c.ClientIP())
	slog.Warn("dev login used", "login", login, "ip", c.ClientIP())
	s.issueTokenPair(c, user.ID, "")
}

const deviceApproveHTML = `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Sidekick 设备授权</title>
  <style>
    :root { color-scheme: dark; }
    * { box-sizing: border-box; }
    body {
      margin: 0; min-height: 100dvh; display: grid; place-items: center; padding: 24px;
      background: #0C0E12; color: #E6EDF3;
      font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    }
    .card {
      width: 100%; max-width: 420px; background: #13161D;
      border: 1px solid #252A36; border-radius: 16px; padding: 24px;
    }
    .brand { display: flex; align-items: center; gap: 10px; font-size: 13px; color: #8B949E; margin-bottom: 18px; }
    .mark {
      width: 10px; height: 10px; border-radius: 2px; transform: rotate(45deg);
      background: #34D399;
    }
    h1 { margin: 0 0 8px; font-size: 20px; font-weight: 600; }
    p.sub { margin: 0 0 20px; font-size: 13px; line-height: 1.5; color: #8B949E; }
    .status {
      display: flex; align-items: center; justify-content: space-between;
      padding: 10px 12px; border-radius: 10px; background: #0D1117; border: 1px solid #252A36;
      font-size: 12px; color: #8B949E; margin-bottom: 16px;
    }
    .status strong { color: #34D399; font-weight: 500; }
    .status button {
      background: none; border: none; color: #8B949E; cursor: pointer; font-size: 12px; padding: 2px 6px;
    }
    .status button:hover { color: #E6EDF3; }
    label { display: block; font-size: 12px; color: #8B949E; margin-bottom: 6px; }
    input {
      width: 100%; height: 48px; padding: 0 14px; border-radius: 10px;
      background: #0D1117; border: 1px solid #252A36; color: #E6EDF3;
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 18px;
      letter-spacing: 0.14em; text-transform: uppercase; outline: none;
    }
    input:focus { border-color: #34D399; }
    .field { margin-bottom: 16px; }
    .btn {
      width: 100%; height: 46px; border: none; border-radius: 10px; cursor: pointer;
      background: #34D399; color: #042218; font-size: 14px; font-weight: 600;
    }
    .btn:disabled { opacity: 0.55; cursor: not-allowed; }
    .msg {
      margin-top: 14px; padding: 12px; border-radius: 10px; font-size: 13px; line-height: 1.5; display: none;
    }
    .msg.ok { display: block; background: #0E2920; border: 1px solid #047857; color: #A7F3D0; }
    .msg.err { display: block; background: #3D151B; border: 1px solid #7F1D1D; color: #FECACA; }
    .hidden { display: none; }
  </style>
</head>
<body>
  <main class="card">
    <div class="brand"><span class="mark"></span><span>sidekick relay · device approval</span></div>
    <h1>批准工作站设备</h1>
    <p class="sub">输入终端 <code>sidekick-bridge login</code> 显示的 8 位授权码，绑定当前电脑到你的 GitHub 账号。</p>

    <div class="status">
      <span id="auth-text">尚未登录 GitHub</span>
      <button id="logout-btn" type="button" class="hidden">退出登录</button>
    </div>

    <form id="approve-form">
      <div class="field">
        <label for="user-code">设备授权码 (User Code)</label>
        <input id="user-code" name="user_code" autocomplete="off" spellcheck="false" placeholder="6W9S4QJM" maxlength="16" required />
      </div>

      <div id="totp-section" class="field hidden">
        <label for="totp-code">两步验证 (TOTP / 恢复码)</label>
        <input id="totp-code" inputmode="numeric" autocomplete="one-time-code" placeholder="000000" maxlength="16" />
      </div>

      <button id="submit-btn" class="btn" type="submit">使用 GitHub 登录并批准</button>
    </form>

    <div id="msg" class="msg"></div>
  </main>

  <script>
    (function () {
      const TOKEN_KEY = "sidekick_device_access_token";
      const CODE_KEY = "sidekick_device_user_code";

      const userCodeEl = document.getElementById("user-code");
      const totpSectionEl = document.getElementById("totp-section");
      const totpCodeEl = document.getElementById("totp-code");
      const authTextEl = document.getElementById("auth-text");
      const logoutBtn = document.getElementById("logout-btn");
      const submitBtn = document.getElementById("submit-btn");
      const msgEl = document.getElementById("msg");
      const formEl = document.getElementById("approve-form");

      let mfaTicket = "";
      let busy = false;

      function showMsg(kind, text) {
        msgEl.className = "msg " + kind;
        msgEl.textContent = text;
      }

      function clearMsg() {
        msgEl.className = "msg";
        msgEl.textContent = "";
      }

      function getToken() {
        return sessionStorage.getItem(TOKEN_KEY) || "";
      }

      function refreshUI() {
        const hasToken = !!getToken();
        if (mfaTicket) {
          authTextEl.textContent = "GitHub 已授权，等待两步验证";
          logoutBtn.classList.add("hidden");
          totpSectionEl.classList.remove("hidden");
          submitBtn.textContent = busy ? "验证中..." : "验证并批准设备";
        } else if (hasToken) {
          authTextEl.innerHTML = "<strong>已登录 GitHub</strong>";
          logoutBtn.classList.remove("hidden");
          totpSectionEl.classList.add("hidden");
          submitBtn.textContent = busy ? "正在批准..." : "批准该设备";
        } else {
          authTextEl.textContent = "尚未登录 GitHub";
          logoutBtn.classList.add("hidden");
          totpSectionEl.classList.add("hidden");
          submitBtn.textContent = busy ? "正在处理..." : "使用 GitHub 登录并批准";
        }
        submitBtn.disabled = busy;
      }

      async function approveWithToken(token) {
        const code = userCodeEl.value.trim().toUpperCase();
        if (!code) {
          showMsg("err", "请先填写设备授权码。");
          return;
        }
        busy = true;
        clearMsg();
        refreshUI();
        try {
          const resp = await fetch("/auth/device/approve", {
            method: "POST",
            headers: {
              "Content-Type": "application/json",
              "Authorization": "Bearer " + token,
            },
            body: JSON.stringify({ user_code: code }),
          });
          const data = await resp.json().catch(() => ({}));
          if (resp.ok) {
            sessionStorage.removeItem(CODE_KEY);
            showMsg("ok", "工作站已批准（授权码 " + code + "）。你可以关闭此页面回到终端继续。");
            return;
          }
          if (resp.status === 401) {
            sessionStorage.removeItem(TOKEN_KEY);
            showMsg("err", "登录凭证已过期，请点击下方按钮重新登录 GitHub。");
            return;
          }
          const errCode = data && data.error && data.error.code;
          if (errCode === "not_found") {
            showMsg("err", "授权码不存在，请核对终端显示的 8 位字符。");
          } else if (errCode === "expired") {
            showMsg("err", "授权码已过期，请在终端重新发起 login。");
          } else if (errCode === "already_used") {
            showMsg("err", "该授权码已经批准过了，可直接回到终端查看结果。");
          } else {
            showMsg("err", (data && data.error && data.error.message) || ("批准失败 (" + resp.status + ")"));
          }
        } catch (err) {
          showMsg("err", "网络请求失败：" + err);
        } finally {
          busy = false;
          refreshUI();
        }
      }

      async function handleOAuthCode(code) {
        busy = true;
        clearMsg();
        refreshUI();
        try {
          const resp = await fetch("/auth/token/exchange", {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ code: code }),
          });
          const data = await resp.json().catch(() => ({}));
          if (resp.status === 202 && data.mfa_ticket) {
            mfaTicket = data.mfa_ticket;
            totpCodeEl.focus();
            return;
          }
          if (resp.ok && data.access_token) {
            sessionStorage.setItem(TOKEN_KEY, data.access_token);
            if (userCodeEl.value.trim()) {
              await approveWithToken(data.access_token);
              return;
            }
          } else {
            showMsg("err", (data && data.error && data.error.message) || "GitHub 登录换取令牌失败。");
          }
        } catch (err) {
          showMsg("err", "交换令牌失败：" + err);
        } finally {
          busy = false;
          refreshUI();
        }
      }

      userCodeEl.addEventListener("input", () => {
        userCodeEl.value = userCodeEl.value.toUpperCase();
        sessionStorage.setItem(CODE_KEY, userCodeEl.value);
      });

      logoutBtn.addEventListener("click", () => {
        sessionStorage.removeItem(TOKEN_KEY);
        mfaTicket = "";
        clearMsg();
        refreshUI();
      });

      formEl.addEventListener("submit", async (event) => {
        event.preventDefault();
        if (busy) return;
        const rawUserCode = userCodeEl.value.trim().toUpperCase();
        if (!rawUserCode) {
          showMsg("err", "请先输入终端显示的设备授权码。");
          userCodeEl.focus();
          return;
        }
        sessionStorage.setItem(CODE_KEY, rawUserCode);

        if (mfaTicket) {
          const totp = totpCodeEl.value.trim();
          if (!totp) {
            showMsg("err", "请输入 TOTP 验证码或恢复码。");
            totpCodeEl.focus();
            return;
          }
          busy = true;
          clearMsg();
          refreshUI();
          try {
            const resp = await fetch("/auth/totp/verify", {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({ mfa_ticket: mfaTicket, code: totp }),
            });
            const data = await resp.json().catch(() => ({}));
            if (resp.ok && data.access_token) {
              mfaTicket = "";
              sessionStorage.setItem(TOKEN_KEY, data.access_token);
              await approveWithToken(data.access_token);
              return;
            }
            showMsg("err", (data && data.error && data.error.message) || "TOTP 验证失败。");
          } catch (err) {
            showMsg("err", "TOTP 请求失败：" + err);
          } finally {
            busy = false;
            refreshUI();
          }
          return;
        }

        const token = getToken();
        if (token) {
          await approveWithToken(token);
          return;
        }

        const redirectURI = location.origin + "/auth/device/approve";
        location.assign("/auth/github/start?redirect_uri=" + encodeURIComponent(redirectURI));
      });

      const params = new URLSearchParams(location.search);
      const qUserCode = params.get("user_code");
      const savedUserCode = sessionStorage.getItem(CODE_KEY) || "";
      userCodeEl.value = (qUserCode || savedUserCode).trim().toUpperCase();

      const authCode = params.get("code");
      if (authCode) {
        history.replaceState(null, "", location.pathname);
        handleOAuthCode(authCode);
      } else {
        refreshUI();
      }
    })();
  </script>
</body>
</html>`

func (s *Server) handleDeviceApprovePage(c *gin.Context) {
	c.Header("Cache-Control", "no-store")
	c.Data(http.StatusOK, "text/html; charset=utf-8", []byte(deviceApproveHTML))
}

func (s *Server) handleDeviceApprove(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	var body struct {
		UserCode string `json:"user_code"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.UserCode == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "user_code required")
		return
	}
	ctx := c.Request.Context()
	if err := s.Store.ApproveDeviceCode(ctx, strings.ToUpper(strings.TrimSpace(body.UserCode)), u.ID); err != nil {
		switch {
		case errors.Is(err, store.ErrNotFound):
			jsonErr(c, http.StatusNotFound, "not_found", "user_code not found")
		case errors.Is(err, store.ErrExpired):
			jsonErr(c, http.StatusGone, "expired", "user_code expired")
		case errors.Is(err, store.ErrUsed):
			jsonErr(c, http.StatusConflict, "already_used", "user_code already approved")
		default:
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to approve device_code")
		}
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, "", "device_code_approved", body.UserCode, c.ClientIP())
	c.JSON(http.StatusOK, gin.H{"ok": true})
}

func (s *Server) handleDeviceToken(c *gin.Context) {
	var body struct {
		DeviceCode string `json:"device_code"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.DeviceCode == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "device_code required")
		return
	}
	ctx := c.Request.Context()
	dc, err := s.Store.ConsumeApprovedDeviceCode(ctx, body.DeviceCode)
	if err != nil {
		if errors.Is(err, store.ErrExpired) {
			jsonErr(c, http.StatusGone, "expired", "device_code expired")
			return
		}
		jsonErr(c, http.StatusNotFound, "not_found", "device_code not found")
		return
	}
	if dc.ApprovedAt == nil || dc.UserID == "" {
		c.JSON(http.StatusAccepted, gin.H{"status": "pending"})
		return
	}
	user, err := s.Store.GetUserByID(ctx, dc.UserID)
	if err != nil || user.DisabledAt != nil {
		jsonErr(c, http.StatusForbidden, "account_disabled", "account is disabled")
		return
	}
	s.issueTokenPair(c, dc.UserID, "")
}

func (s *Server) verifyTOTPCodeNoReplay(user store.User, code string) bool {
	if !totp.Validate(code, user.TOTPSecret) {
		return false
	}
	step := time.Now().Unix() / 30
	s.totpMu.Lock()
	defer s.totpMu.Unlock()
	if prev, ok := s.lastTOTPStep[user.ID]; ok && prev >= step {
		return false
	}
	s.lastTOTPStep[user.ID] = step
	return true
}

func (s *Server) resolveUserFromAuthOrTicket(c *gin.Context, mfaTicket string) (store.User, bool, error) {
	ctx := c.Request.Context()
	authz := c.GetHeader("Authorization")
	if strings.HasPrefix(authz, "Bearer ") {
		tok := strings.TrimSpace(strings.TrimPrefix(authz, "Bearer "))
		claims, err := VerifyAccessToken(s.PrivKey, tok)
		if err != nil {
			return store.User{}, false, errors.New("invalid bearer token")
		}
		if claims.DeviceID != "" {
			dev, derr := s.Store.GetDevice(ctx, claims.DeviceID)
			if derr != nil || dev.RevokedAt != nil {
				return store.User{}, false, errors.New("device revoked")
			}
		}
		u, err := s.Store.GetUserByID(ctx, claims.Subject)
		if err != nil {
			return store.User{}, false, err
		}
		if u.DisabledAt != nil {
			return store.User{}, false, errors.New("account disabled")
		}
		return u, false, nil
	}
	if mfaTicket != "" {
		uid, err := s.Store.GetMFATicket(ctx, mfaTicket)
		if err != nil {
			return store.User{}, false, err
		}
		u, err := s.Store.GetUserByID(ctx, uid)
		if err != nil {
			return store.User{}, false, err
		}
		if u.DisabledAt != nil {
			return store.User{}, false, errors.New("account disabled")
		}
		return u, true, nil
	}
	return store.User{}, false, errors.New("authorization or mfa_ticket required")
}

func (s *Server) handleTOTPEnroll(c *gin.Context) {
	var body struct {
		MFATicket string `json:"mfa_ticket"`
	}
	_ = c.ShouldBindJSON(&body)
	user, _, err := s.resolveUserFromAuthOrTicket(c, body.MFATicket)
	if err != nil {
		jsonErr(c, http.StatusUnauthorized, "unauthorized", err.Error())
		return
	}
	if user.TOTPEnabled {
		jsonErr(c, http.StatusConflict, "totp_already_enabled", "totp already enabled")
		return
	}
	key, err := totp.Generate(totp.GenerateOpts{
		Issuer:      "sidekick-relay",
		AccountName: user.Login,
		Period:      30,
		Digits:      otp.DigitsSix,
		Algorithm:   otp.AlgorithmSHA1,
	})
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate totp secret")
		return
	}
	if err := s.Store.SetUserTOTPSecret(c.Request.Context(), user.ID, key.Secret()); err != nil {
		if errors.Is(err, store.ErrUsed) {
			jsonErr(c, http.StatusConflict, "totp_already_enabled", "totp already enabled")
			return
		}
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to save totp secret")
		return
	}
	c.JSON(http.StatusOK, gin.H{
		"secret":      key.Secret(),
		"otpauth_uri": key.URL(),
	})
}

func (s *Server) handleTOTPConfirm(c *gin.Context) {
	var body struct {
		MFATicket string `json:"mfa_ticket"`
		Code      string `json:"code"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.Code == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "code required")
		return
	}
	user, viaTicket, err := s.resolveUserFromAuthOrTicket(c, body.MFATicket)
	if err != nil {
		jsonErr(c, http.StatusUnauthorized, "unauthorized", err.Error())
		return
	}
	if user.TOTPSecret == "" {
		jsonErr(c, http.StatusBadRequest, "totp_not_enrolled", "call /auth/totp/enroll first")
		return
	}
	if !s.verifyTOTPCodeNoReplay(user, strings.TrimSpace(body.Code)) {
		jsonErr(c, http.StatusUnauthorized, "invalid_totp", "invalid totp code")
		return
	}

	plainCodes := make([]string, 10)
	hashes := make([]string, 10)
	for i := 0; i < 10; i++ {
		rc, err := RandomCode(10, "ABCDEFGHJKLMNPQRSTUVWXYZ23456789")
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate recovery codes")
			return
		}
		h, err := bcrypt.GenerateFromPassword([]byte(rc), bcrypt.MinCost)
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to hash recovery code")
			return
		}
		plainCodes[i] = rc
		hashes[i] = string(h)
	}

	ctx := c.Request.Context()
	if err := s.Store.EnableUserTOTP(ctx, user.ID, hashes); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to enable totp")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, user.ID, "", "totp_enabled", user.Login, c.ClientIP())

	if viaTicket {
		if _, err := s.Store.ConsumeMFATicket(ctx, body.MFATicket); err != nil {
			jsonErr(c, http.StatusUnauthorized, "invalid_ticket", "mfa ticket invalid")
			return
		}
		accessTTL, err := s.Cfg.AccessDuration()
		if err != nil {
			accessTTL = 15 * time.Minute
		}
		refreshTTL, err := s.Cfg.RefreshDuration()
		if err != nil {
			refreshTTL = 720 * time.Hour
		}
		access, expMs, err := IssueAccessToken(s.PrivKey, user.ID, "", accessTTL)
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to issue access token")
			return
		}
		rawRefresh, hashRefresh, err := GenerateOpaqueToken()
		if err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate refresh token")
			return
		}
		if err := s.Store.CreateRefreshToken(ctx, uuid.NewString(), user.ID, uuid.NewString(), hashRefresh, "", time.Now().Add(refreshTTL).UnixMilli()); err != nil {
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to persist refresh token")
			return
		}
		c.JSON(http.StatusOK, gin.H{
			"recovery_codes": plainCodes,
			"access_token":   access,
			"refresh_token":  rawRefresh,
			"expires_at_ms":  expMs,
			"user_id":        user.ID,
		})
		return
	}

	c.JSON(http.StatusOK, gin.H{"recovery_codes": plainCodes})
}

func (s *Server) handleTOTPVerify(c *gin.Context) {
	var body struct {
		MFATicket string `json:"mfa_ticket"`
		Code      string `json:"code"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.MFATicket == "" || body.Code == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "mfa_ticket and code required")
		return
	}
	if !s.Limiter.Allow("totp:" + body.MFATicket) {
		jsonErr(c, http.StatusTooManyRequests, "rate_limited", "too many attempts")
		return
	}
	ctx := c.Request.Context()
	userID, err := s.Store.GetMFATicket(ctx, body.MFATicket)
	if err != nil {
		jsonErr(c, http.StatusUnauthorized, "invalid_ticket", "mfa ticket invalid or expired")
		return
	}
	user, err := s.Store.GetUserByID(ctx, userID)
	if err != nil || user.DisabledAt != nil {
		jsonErr(c, http.StatusForbidden, "account_disabled", "user unavailable")
		return
	}
	if !user.TOTPEnabled {
		jsonErr(c, http.StatusPreconditionRequired, "totp_enroll_required", "must enroll and confirm totp first")
		return
	}

	code := strings.TrimSpace(body.Code)
	valid := s.verifyTOTPCodeNoReplay(user, code)
	if !valid {
		// Check single-use recovery codes.
		hashes, err := s.Store.ListUnusedRecoveryHashes(ctx, user.ID)
		if err == nil {
			for _, h := range hashes {
				if bcrypt.CompareHashAndPassword([]byte(h), []byte(strings.ToUpper(code))) == nil {
					if merr := s.Store.MarkRecoveryCodeUsed(ctx, user.ID, h); merr == nil {
						valid = true
						_ = s.Store.AddAuditEvent(ctx, user.ID, "", "recovery_code_used", "", c.ClientIP())
						break
					}
				}
			}
		}
	}
	if !valid {
		_ = s.Store.AddAuditEvent(ctx, user.ID, "", "totp_failed", "", c.ClientIP())
		jsonErr(c, http.StatusUnauthorized, "invalid_totp", "invalid totp or recovery code")
		return
	}

	if _, err := s.Store.ConsumeMFATicket(ctx, body.MFATicket); err != nil {
		jsonErr(c, http.StatusUnauthorized, "invalid_ticket", "mfa ticket already used")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, user.ID, "", "totp_verified", "", c.ClientIP())
	s.issueTokenPair(c, user.ID, "")
}

func (s *Server) handleTokenRefresh(c *gin.Context) {
	var body struct {
		RefreshToken string `json:"refresh_token"`
	}
	if err := c.ShouldBindJSON(&body); err != nil || body.RefreshToken == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "refresh_token required")
		return
	}
	ctx := c.Request.Context()
	newRaw, newHash, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate token")
		return
	}
	refreshTTL, err := s.Cfg.RefreshDuration()
	if err != nil {
		refreshTTL = 720 * time.Hour
	}
	userID, deviceID, _, err := s.Store.RotateRefreshToken(
		ctx,
		HashToken(body.RefreshToken),
		uuid.NewString(),
		newHash,
		time.Now().Add(refreshTTL).UnixMilli(),
	)
	if err != nil {
		if errors.Is(err, store.ErrTokenReplay) {
			_ = s.Store.AddAuditEvent(ctx, "", "", "refresh_replay", "", c.ClientIP())
		}
		jsonErr(c, http.StatusUnauthorized, "invalid_refresh_token", "refresh token invalid or revoked")
		return
	}
	user, err := s.Store.GetUserByID(ctx, userID)
	if err != nil || user.DisabledAt != nil {
		jsonErr(c, http.StatusForbidden, "account_disabled", "account disabled")
		return
	}
	if deviceID != "" {
		dev, err := s.Store.GetDevice(ctx, deviceID)
		if err != nil || dev.RevokedAt != nil {
			jsonErr(c, http.StatusUnauthorized, "device_revoked", "device revoked")
			return
		}
	}
	accessTTL, err := s.Cfg.AccessDuration()
	if err != nil {
		accessTTL = 15 * time.Minute
	}
	access, expMs, err := IssueAccessToken(s.PrivKey, userID, deviceID, accessTTL)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to issue access token")
		return
	}
	c.JSON(http.StatusOK, gin.H{
		"access_token":  access,
		"refresh_token": newRaw,
		"expires_at_ms": expMs,
		"user_id":       userID,
		"device_id":     deviceID,
	})
}

func (s *Server) handleLogout(c *gin.Context) {
	var body struct {
		RefreshToken string `json:"refresh_token"`
	}
	_ = c.ShouldBindJSON(&body)
	if body.RefreshToken != "" {
		_ = s.Store.RevokeRefreshFamilyByTokenHash(c.Request.Context(), HashToken(body.RefreshToken))
	}
	c.JSON(http.StatusOK, gin.H{"ok": true})
}

func (s *Server) handleCreateDevice(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	var body struct {
		Kind   string `json:"kind"`
		Name   string `json:"name"`
		Pubkey string `json:"pubkey"`
	}
	if err := c.ShouldBindJSON(&body); err != nil ||
		(body.Kind != "phone" && body.Kind != "bridge") ||
		body.Name == "" || body.Pubkey == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "kind (phone|bridge), name, and pubkey required")
		return
	}
	ctx := c.Request.Context()
	dev, err := s.Store.CreateDevice(ctx, store.Device{
		ID:     uuid.NewString(),
		UserID: u.ID,
		Kind:   body.Kind,
		Name:   body.Name,
		Pubkey: body.Pubkey,
	})
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to create device")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, dev.ID, "device_registered", dev.Kind+":"+dev.Name, c.ClientIP())

	accessTTL, _ := s.Cfg.AccessDuration()
	refreshTTL, _ := s.Cfg.RefreshDuration()
	access, expMs, err := IssueAccessToken(s.PrivKey, u.ID, dev.ID, accessTTL)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to issue device token")
		return
	}
	rawRefresh, hashRefresh, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate refresh token")
		return
	}
	if err := s.Store.CreateRefreshToken(ctx, uuid.NewString(), u.ID, uuid.NewString(), hashRefresh, dev.ID, time.Now().Add(refreshTTL).UnixMilli()); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to store refresh token")
		return
	}
	c.JSON(http.StatusOK, gin.H{
		"device_id":     dev.ID,
		"device":        dev,
		"access_token":  access,
		"refresh_token": rawRefresh,
		"expires_at_ms": expMs,
	})
}

func (s *Server) handleListDevices(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	devs, err := s.Store.ListDevicesByUser(c.Request.Context(), u.ID)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to list devices")
		return
	}
	type devOut struct {
		store.Device
		Online bool `json:"online"`
	}
	out := make([]devOut, 0, len(devs))
	for _, d := range devs {
		online := false
		if s.IsDeviceOnline != nil {
			online = s.IsDeviceOnline(d.ID)
		}
		out = append(out, devOut{Device: d, Online: online})
	}
	c.JSON(http.StatusOK, gin.H{"devices": out})
}

func (s *Server) handleEnrollCreate(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	claims := c.MustGet(ctxClaimsKey).(*Claims)
	if claims.DeviceID == "" {
		jsonErr(c, http.StatusForbidden, "device_required", "must register bridge device first")
		return
	}
	ctx := c.Request.Context()
	dev, err := s.Store.GetDevice(ctx, claims.DeviceID)
	if err != nil || dev.Kind != "bridge" || dev.RevokedAt != nil {
		jsonErr(c, http.StatusForbidden, "bridge_device_required", "valid bridge device credential required")
		return
	}

	userCode, err := RandomCode(6, "0123456789")
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate user_code")
		return
	}
	pollTok, _, err := GenerateOpaqueToken()
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to generate poll_token")
		return
	}
	enrollID := uuid.NewString()
	exp := time.Now().Add(5 * time.Minute).UnixMilli()
	if err := s.Store.CreateEnrollment(ctx, store.Enrollment{
		ID:             enrollID,
		BridgeDeviceID: dev.ID,
		UserCode:       userCode,
		PollToken:      pollTok,
		UserID:         u.ID,
		ExpiresAt:      exp,
	}); err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to create enrollment")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, dev.ID, "enroll_created", enrollID, c.ClientIP())
	c.JSON(http.StatusOK, gin.H{
		"enroll_id":  enrollID,
		"user_code":  userCode,
		"poll_token": pollTok,
		"expires_at": exp,
	})
}

func (s *Server) handleEnrollPoll(c *gin.Context) {
	claims := c.MustGet(ctxClaimsKey).(*Claims)
	token := c.Query("token")
	if token == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "token required")
		return
	}
	enr, err := s.Store.GetEnrollmentByPollToken(c.Request.Context(), token)
	if err != nil {
		jsonErr(c, http.StatusNotFound, "not_found", "enrollment not found")
		return
	}
	if enr.BridgeDeviceID != claims.DeviceID {
		jsonErr(c, http.StatusForbidden, "forbidden", "enrollment belongs to another device")
		return
	}
	if enr.ApprovedAt != nil {
		c.JSON(http.StatusOK, gin.H{
			"status":          "approved",
			"user_id":         enr.UserID,
			"phone_device_id": enr.PhoneDeviceID,
			"phone_pubkey":    enr.PhonePubkey,
		})
		return
	}
	if time.Now().UnixMilli() > enr.ExpiresAt {
		c.JSON(http.StatusOK, gin.H{"status": "expired"})
		return
	}
	c.JSON(http.StatusOK, gin.H{"status": "pending"})
}

func (s *Server) handleEnrollApprove(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	claims := c.MustGet(ctxClaimsKey).(*Claims)
	if !s.Limiter.Allow("enroll:" + u.ID) {
		jsonErr(c, http.StatusTooManyRequests, "rate_limited", "too many attempts")
		return
	}
	var body struct {
		EnrollID string `json:"enroll_id"`
		EID      string `json:"eid"`
		UserCode string `json:"user_code"`
		DeviceID string `json:"device_id"`
	}
	if err := c.ShouldBindJSON(&body); err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "invalid body")
		return
	}
	enrollID := body.EnrollID
	if enrollID == "" {
		enrollID = body.EID
	}
	if enrollID == "" && body.UserCode == "" {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "enroll_id or user_code required")
		return
	}
	phoneID := body.DeviceID
	if phoneID == "" {
		phoneID = claims.DeviceID
	}
	if phoneID == "" {
		jsonErr(c, http.StatusBadRequest, "device_required", "phone device_id required")
		return
	}
	ctx := c.Request.Context()
	phone, err := s.Store.GetDevice(ctx, phoneID)
	if err != nil || phone.UserID != u.ID || phone.Kind != "phone" || phone.RevokedAt != nil {
		jsonErr(c, http.StatusForbidden, "invalid_phone_device", "valid phone device required")
		return
	}
	enr, err := s.Store.ApproveEnrollment(ctx, enrollID, strings.TrimSpace(body.UserCode), u.ID, phone)
	if err != nil {
		switch {
		case errors.Is(err, store.ErrNotFound):
			jsonErr(c, http.StatusNotFound, "not_found", "enrollment not found")
		case errors.Is(err, store.ErrExpired):
			jsonErr(c, http.StatusGone, "expired", "enrollment expired")
		case errors.Is(err, store.ErrUsed):
			jsonErr(c, http.StatusConflict, "already_used", "enrollment already approved")
		default:
			jsonErr(c, http.StatusInternalServerError, "internal", "failed to approve enrollment")
		}
		return
	}
	bridge, _ := s.Store.GetDevice(ctx, enr.BridgeDeviceID)
	_ = s.Store.AddAuditEvent(ctx, u.ID, phone.ID, "enroll_approved", enr.BridgeDeviceID, c.ClientIP())
	c.JSON(http.StatusOK, gin.H{
		"ok":               true,
		"enroll_id":        enr.ID,
		"bridge_device_id": enr.BridgeDeviceID,
		"bridge_name":      bridge.Name,
		"bridge_pubkey":    bridge.Pubkey,
	})
}

func (s *Server) handleRevokeDevice(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	devID := c.Param("id")
	ctx := c.Request.Context()
	if err := s.Store.RevokeDevice(ctx, u.ID, devID); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			jsonErr(c, http.StatusNotFound, "not_found", "device not found")
			return
		}
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to revoke device")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, devID, "device_revoked", "", c.ClientIP())
	if s.OnDeviceRevoked != nil {
		s.OnDeviceRevoked(devID)
	}
	c.JSON(http.StatusOK, gin.H{"ok": true})
}

func (s *Server) handleSetDevicePush(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	devID := c.Param("id")
	var req struct {
		Endpoint string `json:"endpoint"`
		Kind     string `json:"kind"`
	}
	if err := c.ShouldBindJSON(&req); err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "invalid json body")
		return
	}
	allowPrivate := s.PushSender != nil && s.PushSender.AllowPrivate
	cleanURL, err := push.ValidateEndpoint(req.Endpoint, allowPrivate)
	if err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_push_endpoint", err.Error())
		return
	}
	kind, err := push.NormalizeKind(req.Kind)
	if err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_push_kind", err.Error())
		return
	}
	ctx := c.Request.Context()
	if err := s.Store.SetDevicePush(ctx, u.ID, devID, cleanURL, kind); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			jsonErr(c, http.StatusNotFound, "not_found", "phone device not found")
			return
		}
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to save push endpoint")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, devID, "device_push_updated", kind, c.ClientIP())
	c.JSON(http.StatusOK, gin.H{
		"ok":            true,
		"push_endpoint": cleanURL,
		"push_kind":     kind,
	})
}

func (s *Server) handleClearDevicePush(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	devID := c.Param("id")
	ctx := c.Request.Context()
	if err := s.Store.ClearDevicePush(ctx, u.ID, devID); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			jsonErr(c, http.StatusNotFound, "not_found", "device not found")
			return
		}
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to clear push endpoint")
		return
	}
	_ = s.Store.AddAuditEvent(ctx, u.ID, devID, "device_push_cleared", "", c.ClientIP())
	c.JSON(http.StatusOK, gin.H{"ok": true})
}

func (s *Server) handleTestDevicePush(c *gin.Context) {
	u := c.MustGet(ctxUserKey).(store.User)
	devID := c.Param("id")
	ctx := c.Request.Context()
	dev, err := s.Store.GetDevice(ctx, devID)
	if err != nil || dev.RevokedAt != nil || dev.UserID != u.ID || dev.Kind != "phone" {
		jsonErr(c, http.StatusNotFound, "not_found", "phone device not found")
		return
	}
	if strings.TrimSpace(dev.PushEndpoint) == "" {
		jsonErr(c, http.StatusBadRequest, "push_not_configured", "push endpoint is not configured for this device")
		return
	}
	sender := s.PushSender
	if sender == nil {
		sender = push.NewSender()
	}
	if err := sender.Send(ctx, dev.ID, dev.PushEndpoint, dev.PushKind, push.Notification{
		Version:   1,
		Kind:      "test",
		Timestamp: time.Now().UnixMilli(),
	}); err != nil {
		jsonErr(c, http.StatusBadGateway, "push_delivery_failed", err.Error())
		return
	}
	c.JSON(http.StatusOK, gin.H{"ok": true})
}

func (s *Server) handleAdminUsers(c *gin.Context) {
	users, err := s.Store.ListUsers(c.Request.Context())
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to list users")
		return
	}
	// Per-user audit footprint gives the console a "last seen / event count"
	// column without a second request per row.
	activity, err := s.Store.UserActivityByUser(c.Request.Context())
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to aggregate user activity")
		return
	}

	type userView struct {
		ID          string `json:"id"`
		GHID        int64  `json:"gh_id"`
		Login       string `json:"login"`
		DisplayName string `json:"display_name"`
		AvatarURL   string `json:"avatar_url,omitempty"`
		TOTPEnabled bool   `json:"totp_enabled"`
		DisabledAt  *int64 `json:"disabled_at,omitempty"`
		CreatedAt   int64  `json:"created_at"`
		LastSeenAt  int64  `json:"last_seen_at,omitempty"`
		AuditEvents int64  `json:"audit_events"`
	}
	out := make([]userView, 0, len(users))
	for _, u := range users {
		view := userView{
			ID:          u.ID,
			GHID:        u.GHID,
			Login:       u.Login,
			DisplayName: u.DisplayName,
			AvatarURL:   u.AvatarURL,
			TOTPEnabled: u.TOTPEnabled,
			DisabledAt:  u.DisabledAt,
			CreatedAt:   u.CreatedAt,
		}
		if a, ok := activity[u.ID]; ok {
			view.LastSeenAt = a.LastSeen
			view.AuditEvents = a.Events
		}
		out = append(out, view)
	}
	c.JSON(http.StatusOK, gin.H{"users": out})
}

// auditDaily is one bar of the console's 14-day activity histogram.
type auditDaily struct {
	DayStart int64 `json:"day_start"`
	Total    int   `json:"total"`
	Negative int   `json:"negative"`
}

// negativeEvents are the audit events that end or refuse access; the console
// paints only these in red.
var negativeEvents = map[string]struct{}{
	"login_denied":       {},
	"account_disabled":   {},
	"device_revoked":     {},
	"device_revoke":      {},
	"refresh_replay":     {},
	"totp_failed":        {},
	"admin_user_patched": {},
	"device_code_denied": {},
}

// handleAdminAuditStats returns per-day event counts for the last `days` local
// days, so the console can draw activity without paging the whole audit log.
func (s *Server) handleAdminAuditStats(c *gin.Context) {
	days, _ := strconv.Atoi(c.Query("days"))
	if days <= 0 || days > 90 {
		days = 14
	}
	now := time.Now()
	firstDay := time.Date(now.Year(), now.Month(), now.Day(), 0, 0, 0, 0, now.Location()).
		AddDate(0, 0, -(days - 1))

	rows, err := s.Store.AuditEventCountsSince(c.Request.Context(), firstDay.UnixMilli(), 20000)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to aggregate audit events")
		return
	}

	buckets := make([]auditDaily, days)
	for i := range buckets {
		buckets[i].DayStart = firstDay.AddDate(0, 0, i).UnixMilli()
	}
	index := func(ts int64) int {
		t := time.UnixMilli(ts).In(now.Location())
		day := time.Date(t.Year(), t.Month(), t.Day(), 0, 0, 0, 0, t.Location())
		offset := int(day.Sub(firstDay).Hours() / 24)
		if offset < 0 || offset >= days {
			return -1
		}
		return offset
	}
	for _, row := range rows {
		if i := index(row.TS); i >= 0 {
			buckets[i].Total++
			if _, bad := negativeEvents[row.Event]; bad {
				buckets[i].Negative++
			}
		}
	}
	c.JSON(http.StatusOK, gin.H{"days": buckets})
}

func (s *Server) handleAdminAudit(c *gin.Context) {
	limit, _ := strconv.Atoi(c.Query("limit"))
	offset, _ := strconv.Atoi(c.Query("offset"))
	evs, err := s.Store.ListAuditEvents(c.Request.Context(), limit, offset)
	if err != nil {
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to list audit events")
		return
	}
	c.JSON(http.StatusOK, gin.H{"events": evs})
}

func (s *Server) handleAdminPatchUser(c *gin.Context) {
	admin := c.MustGet(ctxUserKey).(store.User)
	targetID := c.Param("id")
	var body struct {
		Disabled bool `json:"disabled"`
	}
	if err := c.ShouldBindJSON(&body); err != nil {
		jsonErr(c, http.StatusBadRequest, "invalid_request", "disabled bool required")
		return
	}
	ctx := c.Request.Context()
	if err := s.Store.SetUserDisabled(ctx, targetID, body.Disabled); err != nil {
		if errors.Is(err, store.ErrNotFound) {
			jsonErr(c, http.StatusNotFound, "not_found", "user not found")
			return
		}
		jsonErr(c, http.StatusInternalServerError, "internal", "failed to update user")
		return
	}
	if body.Disabled && s.OnDeviceRevoked != nil {
		if devs, derr := s.Store.ListDevicesByUser(ctx, targetID); derr == nil {
			for _, d := range devs {
				s.OnDeviceRevoked(d.ID)
			}
		}
	}
	_ = s.Store.AddAuditEvent(ctx, admin.ID, "", "admin_user_patched", fmt.Sprintf("%s:disabled=%v", targetID, body.Disabled), c.ClientIP())
	c.JSON(http.StatusOK, gin.H{"ok": true})
}
