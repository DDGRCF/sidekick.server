// sidekick-bridge is the local daemon that exposes sidekick.nvim sessions to
// local ctl clients and paired remote clients over an encrypted channel.
package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"flag"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"syscall"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/bridge"
	"github.com/DDGRCF/sidekick.server/internal/config"
	"github.com/DDGRCF/sidekick.server/internal/logging"
	"github.com/DDGRCF/sidekick.server/internal/noise"
	"github.com/DDGRCF/sidekick.server/internal/relayclient"
)

var version = "dev"

func main() {
	if len(os.Args) < 2 {
		usage()
		os.Exit(2)
	}
	switch os.Args[1] {
	case "-version", "--version", "version":
		fmt.Printf("sidekick-bridge %s\n", version)
	case "serve":
		if err := runServe(os.Args[2:]); err != nil {
			slog.Error("serve failed", "err", err)
			os.Exit(1)
		}
	case "stop":
		if err := runStop(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "status":
		if err := runStatus(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "ctl":
		if err := runCtl(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "login":
		if err := runLogin(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "logout":
		if err := runLogout(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "whoami":
		if err := runWhoami(); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	case "enroll":
		if err := runEnroll(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
	default:
		usage()
		os.Exit(2)
	}
}

func usage() {
	fmt.Fprintln(os.Stderr, "usage: sidekick-bridge <serve|stop|status|ctl|login|logout|whoami|enroll|version>")
}

func resolveBridgeCfgPath(cfgFlag string) string {
	if cfgFlag != "" {
		return cfgFlag
	}
	if p, err := config.DefaultBridgeConfigPath(); err == nil {
		return p
	}
	return ""
}

func loadBridgeCfg(cfgFlag string) (config.BridgeConfig, error) {
	resolved := resolveBridgeCfgPath(cfgFlag)
	if resolved == "" {
		return config.DefaultBridgeConfig(), nil
	}
	return config.LoadBridge(resolved)
}

func runServe(args []string) error {
	fs := flag.NewFlagSet("serve", flag.ContinueOnError)
	cfgPath := fs.String("config", "", "path to config.toml")
	sockPath := fs.String("socket", config.DefaultBridgeSocketPath(), "unix socket path")
	if err := fs.Parse(args); err != nil {
		return err
	}
	cfg, err := loadBridgeCfg(*cfgPath)
	if err != nil {
		return err
	}
	logger := logging.Setup(logging.Options{Level: cfg.LogLevel, Format: cfg.LogFormat})
	svc, err := bridge.NewService(cfg)
	if err != nil {
		return err
	}
	svc.ConfigPath = resolveBridgeCfgPath(*cfgPath)
	defer svc.Close()

	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()

	var rc *relayclient.Client
	var extra bridge.ExtraHandler

	cfgDir, err := config.DefaultBridgeConfigDir()
	if err == nil {
		dev, derr := bridge.LoadDevice(cfgDir)
		creds, cerr := bridge.LoadCredentials(cfgDir)
		if derr == nil && cerr == nil && dev.DeviceID != "" {
			idKey, ierr := bridge.LoadOrCreateIdentity(filepath.Join(cfgDir, "identity.key"))
			dataDir, _ := config.DefaultBridgeDataDir()
			peers, perr := noise.LoadPeerStore(filepath.Join(dataDir, "peers.json"))
			if ierr == nil && perr == nil {
				dhKey, kerr := noise.DHKeyFromPrivate(idKey.Private)
				if kerr == nil {
					authClient := bridge.NewAuthClient(dev.RelayURL, cfgDir)
					var rh *bridge.RemoteHandler
					rc = relayclient.New(
						dev.RelayURL,
						dev.DeviceID,
						cfgDir,
						dhKey,
						peers,
						svc.Audit,
						authClient,
						creds,
						nil,
					)
					rh = bridge.NewRemoteHandler(svc, "sidekick-bridge/"+version, rc.SendFrame)
					rc.OnFrame = rh.HandleFrame
					rc.OnPeerOffline = rh.DropPeer

					extra = func(_ context.Context, req bridge.ControlRequest) (bridge.ControlResponse, bool) {
						if req.Cmd != "enroll_psk" {
							return bridge.ControlResponse{}, false
						}
						psk, err := base64.StdEncoding.DecodeString(req.PSK)
						if err != nil || len(psk) != 32 {
							return bridge.ControlResponse{OK: false, Code: "INVALID_ARGUMENT", Error: "invalid psk"}, true
						}
						rc.SetEnrollPSK(psk, 5*time.Minute)
						return bridge.ControlResponse{OK: true}, true
					}

					pushWatcher := bridge.NewPushWatcher(svc.Runtime, rc.SendPushNotify)
					go pushWatcher.Run(ctx)

					go func() {
						if rerr := rc.Run(ctx); rerr != nil && ctx.Err() == nil {
							slog.Error("relayclient stopped", "err", rerr)
						}
					}()
				}
			}
		}
	}

	srv := bridge.NewSocketServer(svc, *sockPath, extra, stop)
	logger.Info("sidekick-bridge starting",
		"version", version,
		"socket", *sockPath,
		"relay_enabled", rc != nil,
		"relay_url", cfg.RelayURL,
		"workspaces", len(cfg.Workspaces),
		"tools", len(cfg.Tools),
		"log_level", logging.ParseLevel(cfg.LogLevel).String(),
		"log_format", cfg.LogFormat,
	)
	return srv.ListenAndServe(ctx)
}

func runStop(args []string) error {
	fs := flag.NewFlagSet("stop", flag.ContinueOnError)
	sockPath := fs.String("socket", config.DefaultBridgeSocketPath(), "unix socket path")
	if err := fs.Parse(args); err != nil {
		return err
	}
	resp, err := bridge.CallSocket(*sockPath, bridge.ControlRequest{Cmd: "stop"})
	if err != nil {
		return err
	}
	if !resp.OK {
		return fmt.Errorf("%s: %s", resp.Code, resp.Error)
	}
	fmt.Println("stopped")
	return nil
}

func runStatus(args []string) error {
	fs := flag.NewFlagSet("status", flag.ContinueOnError)
	sockPath := fs.String("socket", config.DefaultBridgeSocketPath(), "unix socket path")
	if err := fs.Parse(args); err != nil {
		return err
	}
	resp, err := bridge.CallSocket(*sockPath, bridge.ControlRequest{Cmd: "status"})
	if err != nil {
		return err
	}
	b, _ := json.MarshalIndent(resp, "", "  ")
	fmt.Println(string(b))
	return nil
}

func runCtl(args []string) error {
	if len(args) < 1 {
		return fmt.Errorf("usage: sidekick-bridge ctl <sessions|start|capture|input|keys|stop|status|messages|history> [flags]")
	}
	sub := args[0]
	rest := args[1:]
	fs := flag.NewFlagSet("ctl "+sub, flag.ContinueOnError)
	sockPath := fs.String("socket", config.DefaultBridgeSocketPath(), "unix socket path")
	id := fs.String("id", "", "session id")
	tool := fs.String("tool", "", "tool name")
	cwd := fs.String("cwd", "", "working directory")
	resume := fs.String("resume", "", "conversation id to resume")
	instance := fs.String("instance", "", "instance id")
	text := fs.String("text", "", "input text")
	submit := fs.Bool("submit", false, "press Enter after input")
	key := fs.String("key", "", "comma-separated keys")
	lines := fs.Int("lines", 2000, "capture lines")
	conv := fs.String("conv", "", "conversation id")
	after := fs.Uint64("after", 0, "after seq")
	limit := fs.Uint("limit", 100, "limit")
	if err := fs.Parse(rest); err != nil {
		return err
	}

	req := bridge.ControlRequest{
		Cmd:      sub,
		ID:       *id,
		Tool:     *tool,
		Cwd:      *cwd,
		Resume:   *resume,
		Instance: *instance,
		Text:     *text,
		Submit:   *submit,
		Lines:    *lines,
		Conv:     *conv,
		After:    *after,
		Limit:    uint32(*limit),
	}
	if *key != "" {
		req.Keys = strings.Split(*key, ",")
	}
	resp, err := bridge.CallSocket(*sockPath, req)
	if err != nil {
		return err
	}
	if !resp.OK {
		return fmt.Errorf("%s: %s", resp.Code, resp.Error)
	}
	if sub == "capture" {
		fmt.Print(resp.ANSI)
		return nil
	}
	b, _ := json.MarshalIndent(resp, "", "  ")
	fmt.Println(string(b))
	return nil
}

func runLogin(args []string) error {
	fs := flag.NewFlagSet("login", flag.ContinueOnError)
	cfgPath := fs.String("config", "", "path to config.toml")
	relayFlag := fs.String("relay", "", "relay URL override")
	nameFlag := fs.String("name", "", "device name override")
	devFlag := fs.Bool("dev", false, "auto-approve device code via local loopback dev_login")
	if err := fs.Parse(args); err != nil {
		return err
	}
	cfg, err := loadBridgeCfg(*cfgPath)
	if err != nil {
		return err
	}
	relayURL := *relayFlag
	if relayURL == "" {
		relayURL = cfg.RelayURL
	}
	if relayURL == "" {
		return fmt.Errorf("relay_url not configured; pass --relay or set relay_url in config.toml")
	}
	cfgDir, err := config.DefaultBridgeConfigDir()
	if err != nil {
		return err
	}
	client := bridge.NewAuthClient(relayURL, cfgDir)
	ctx := context.Background()
	dc, err := client.StartDeviceLogin(ctx)
	if err != nil {
		return err
	}
	if *devFlag {
		if err := client.ApproveDeviceLoginViaDev(ctx, dc.UserCode); err != nil {
			return err
		}
		fmt.Printf("Dev-approved device code %s via %s\n", dc.UserCode, relayURL)
	} else {
		fmt.Printf("Open in browser: %s\nUser code: %s\n", dc.VerificationURI, dc.UserCode)
	}
	dev, _, err := client.PollAndRegisterDevice(ctx, dc, *nameFlag, bridge.RelayWSURL(relayURL))
	if err != nil {
		return err
	}
	fmt.Printf("Logged in! device_id=%s fingerprint=%s\n", dev.DeviceID, bridge.FingerprintFromBase64(dev.Pubkey))
	return nil
}

func runLogout(args []string) error {
	fs := flag.NewFlagSet("logout", flag.ContinueOnError)
	cfgPath := fs.String("config", "", "path to config.toml")
	if err := fs.Parse(args); err != nil {
		return err
	}
	cfgDir, err := config.DefaultBridgeConfigDir()
	if err != nil {
		return err
	}
	relayURL := ""
	if dev, derr := bridge.LoadDevice(cfgDir); derr == nil {
		relayURL = dev.RelayURL
	} else if cfg, cerr := loadBridgeCfg(*cfgPath); cerr == nil {
		relayURL = cfg.RelayURL
	}
	client := bridge.NewAuthClient(relayURL, cfgDir)
	if err := client.Logout(context.Background()); err != nil {
		return err
	}
	fmt.Println("logged out")
	return nil
}

func runWhoami() error {
	cfgDir, err := config.DefaultBridgeConfigDir()
	if err != nil {
		return err
	}
	dev, err := bridge.LoadDevice(cfgDir)
	if err != nil {
		return fmt.Errorf("not logged in (run `sidekick-bridge login` first): %w", err)
	}
	fmt.Printf("device_id:   %s\ndevice_name: %s\nrelay_url:   %s\nfingerprint: %s\n",
		dev.DeviceID, dev.DeviceName, dev.RelayURL, bridge.FingerprintFromBase64(dev.Pubkey))
	return nil
}

func runEnroll(args []string) error {
	fs := flag.NewFlagSet("enroll", flag.ContinueOnError)
	sockPath := fs.String("socket", config.DefaultBridgeSocketPath(), "unix socket path")
	defaultPNG := ""
	if home, herr := os.UserHomeDir(); herr == nil {
		defaultPNG = filepath.Join(home, ".local", "state", "sidekick-bridge", "enroll-qr.png")
	}
	pngPath := fs.String("png", defaultPNG, "optional output path for scannable PNG QR image")
	if err := fs.Parse(args); err != nil {
		return err
	}
	cfgDir, err := config.DefaultBridgeConfigDir()
	if err != nil {
		return err
	}
	dev, err := bridge.LoadDevice(cfgDir)
	if err != nil {
		return fmt.Errorf("请先 login (`sidekick-bridge login`)")
	}
	creds, err := bridge.LoadCredentials(cfgDir)
	if err != nil {
		return fmt.Errorf("请先 login (`sidekick-bridge login`)")
	}
	psk, err := noise.GeneratePSK()
	if err != nil {
		return err
	}
	defer noise.ZeroBytes(psk)

	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer cancel()

	authClient := bridge.NewAuthClient(dev.RelayURL, cfgDir)
	enr, creds, err := authClient.CreateEnrollment(ctx, creds)
	if err != nil {
		return err
	}

	pskB64 := base64.StdEncoding.EncodeToString(psk)
	// If daemon is already running, hand off the one-time PSK over the unix socket.
	if resp, serr := bridge.CallSocket(*sockPath, bridge.ControlRequest{Cmd: "enroll_psk", PSK: pskB64}); serr != nil || !resp.OK {
		slog.Warn("bridge daemon not running on socket; start `sidekick-bridge serve` before scanning or keep enroll running", "err", serr)
	}

	qrPayload, _ := json.Marshal(map[string]any{
		"v":     1,
		"relay": dev.RelayURL,
		"eid":   enr.EnrollID,
		"pk":    dev.Pubkey,
		"psk":   pskB64,
	})
	if ascii, qerr := bridge.RenderASCIIQR(string(qrPayload)); qerr == nil {
		fmt.Print(ascii)
	}
	if *pngPath != "" {
		if perr := bridge.WriteQRPNG(*pngPath, string(qrPayload)); perr == nil {
			fmt.Printf("QR PNG: %s\n", *pngPath)
		}
	}
	fmt.Printf("QR payload: %s\nManual 6-digit code: %s\nWaiting for phone approval...\n", string(qrPayload), enr.UserCode)

	ticker := time.NewTicker(2 * time.Second)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
			poll, err := authClient.PollEnrollment(ctx, creds, enr.PollToken)
			if err != nil {
				continue
			}
			switch poll.Status {
			case "approved":
				fmt.Printf("Approved by phone device %s!\n", poll.PhoneDeviceID)
				return nil
			case "expired":
				return fmt.Errorf("enrollment expired")
			}
		}
	}
}
