// sidekick-relay is the public relay server that handles authentication,
// device management, and E2E-encrypted WebSocket forwarding.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	"log/slog"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/auth"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/logging"
	"github.com/DDGRCF/sidekick.server/internal/push"
	"github.com/DDGRCF/sidekick.server/internal/relayhub"
	"github.com/DDGRCF/sidekick.server/internal/store"
)

var version = "dev"

func main() {
	showVersion := flag.Bool("version", false, "print version and exit")
	cfgPath := flag.String("config", "/etc/sidekick-relay/relay.toml", "path to relay.toml")
	flag.Parse()

	if *showVersion {
		fmt.Printf("sidekick-relay %s\n", version)
		return
	}

	cfg, err := config.LoadRelay(*cfgPath)
	if err != nil {
		slog.Error("load relay config", "err", err)
		os.Exit(1)
	}
	logger := logging.Setup(logging.Options{Level: cfg.LogLevel, Format: cfg.LogFormat})
	st, err := store.Open(cfg.DBPath)
	if err != nil {
		slog.Error("open sqlite db", "err", err)
		os.Exit(1)
	}
	defer func() {
		_ = st.Close()
	}()

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	if err := st.Migrate(ctx); err != nil {
		slog.Error("migrate sqlite db", "err", err)
		os.Exit(1)
	}
	priv, err := auth.LoadOrCreateEd25519Key(cfg.JWTKeyPath)
	if err != nil {
		slog.Error("load jwt key", "err", err)
		os.Exit(1)
	}

	pushSender := push.NewSender()
	authSrv := auth.NewServer(cfg, st, priv)
	hub := relayhub.New(st)
	authSrv.PushSender = pushSender
	hub.PushSender = pushSender
	authSrv.WSHandler = hub.ServeGin
	authSrv.OnDeviceRevoked = hub.RevokeDevice
	authSrv.IsDeviceOnline = hub.IsOnline

	httpSrv := &http.Server{
		Addr:              cfg.Listen,
		Handler:           authSrv.Router(),
		ReadHeaderTimeout: 10 * time.Second,
	}

	go func() {
		<-ctx.Done()
		shCtx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		_ = httpSrv.Shutdown(shCtx)
	}()

	logger.Info("sidekick-relay starting",
		"version", version,
		"addr", cfg.Listen,
		"public_url", cfg.PublicURL,
		"db", cfg.DBPath,
		"admins", len(cfg.AdminLogins),
		"require_totp", cfg.RequireTOTP,
		"dev_login", cfg.DevLogin,
		"log_level", logging.ParseLevel(cfg.LogLevel).String(),
		"log_format", cfg.LogFormat,
	)
	if err := httpSrv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
		slog.Error("relay listen failed", "err", err)
		os.Exit(1)
	}
}
