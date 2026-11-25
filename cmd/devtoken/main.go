// Command devtoken seeds a throwaway relay database and mints an admin access
// token for it, so the embedded admin console can be opened in a browser
// without going through GitHub OAuth. Development aid only; never deployed.
package main

import (
	"context"
	"flag"
	"fmt"
	"log"
	"os"
	"time"

	"github.com/DDGRCF/sidekick.server/internal/auth"
	"github.com/DDGRCF/sidekick.server/internal/store"
)

func main() {
	dbPath := flag.String("db", "", "sqlite database path")
	login := flag.String("login", "ddgrcf", "admin login to mint a token for")
	flag.Parse()
	if *dbPath == "" {
		log.Fatal("-db required")
	}

	ctx := context.Background()
	st, err := store.Open(*dbPath)
	if err != nil {
		log.Fatal(err)
	}
	defer func() {
		_ = st.Close()
	}()
	if err := st.Migrate(ctx); err != nil {
		log.Fatal(err)
	}

	now := time.Now().UnixMilli()
	seed := []struct {
		id, login, name string
		ghID            int64
		totp            bool
		disabled        bool
		created         int64
	}{
		{"8f14e45f-ceea-467f-a8b8-1c0f0d3b2a01", "ddgrcf", "Damir", 1045823, true, false, now - 30*86400e3},
		{"b2c3d4e5-f6a7-4b8c-9d0e-1f2a3b4c5d6e", "alice", "Alice Zhang", 22519007, false, false, now - 12*86400e3},
		{"c3d4e5f6-a7b8-4c9d-8e0f-2a3b4c5d6e7f", "bob-work", "", 778812, false, true, now - 60*86400e3},
		{"d4e5f6a7-b8c9-4d0e-9f1a-3b4c5d6e7f80", "carol", "Carol Ng", 9912003, true, false, now - 4*86400e3},
	}
	adminID := ""
	for _, u := range seed {
		if _, err := st.UpsertGitHubUser(ctx, u.id, u.ghID, u.login, u.name, ""); err != nil {
			log.Fatal(err)
		}
		if u.totp {
			if err := st.EnableUserTOTP(ctx, u.id, nil); err != nil {
				log.Fatal(err)
			}
		}
		if u.disabled {
			if err := st.SetUserDisabled(ctx, u.id, true); err != nil {
				log.Fatal(err)
			}
		}
		if u.login == *login {
			adminID = u.id
		}
	}
	if adminID == "" {
		log.Fatalf("login %q not in seed set", *login)
	}

	events := []struct {
		user, device, event, detail, ip string
		ago                             time.Duration
	}{
		{"8f14e45f-ceea-467f-a8b8-1c0f0d3b2a01", "", "totp_verified", "", "203.0.113.24", 3 * time.Minute},
		{"8f14e45f-ceea-467f-a8b8-1c0f0d3b2a01", "", "login_oauth", "ddgrcf", "203.0.113.24", 4 * time.Minute},
		{"b2c3d4e5-f6a7-4b8c-9d0e-1f2a3b4c5d6e", "", "device_code_approved", "B7KQ2M4P", "203.0.113.24", 26 * time.Minute},
		{"c3d4e5f6-a7b8-4c9d-8e0f-2a3b4c5d6e7f", "", "login_denied", "bob-work", "198.51.100.7", 48 * time.Minute},
		{"d4e5f6a7-b8c9-4d0e-9f1a-3b4c5d6e7f80", "9a8b7c6d-0000-4000-8000-00000000ab12", "device_revoked", "phone/pixel-8", "203.0.113.24", 2 * time.Hour},
		{"8f14e45f-ceea-467f-a8b8-1c0f0d3b2a01", "", "admin_user_patched", "c3d4e5f6-…:disabled=true", "203.0.113.24", 3 * time.Hour},
		{"", "", "refresh_replay", "", "198.51.100.7", 5 * time.Hour},
		{"b2c3d4e5-f6a7-4b8c-9d0e-1f2a3b4c5d6e", "", "totp_failed", "", "198.51.100.7", 9 * time.Hour},
	}
	for _, e := range events {
		if err := st.AddAuditEvent(ctx, e.user, e.device, e.event, e.detail, e.ip); err != nil {
			log.Fatal(err)
		}
	}

	priv, err := auth.LoadOrCreateEd25519Key(os.Getenv("JWT_KEY"))
	if err != nil {
		log.Fatal(err)
	}
	tok, _, err := auth.IssueAccessToken(priv, adminID, "", 12*time.Hour)
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(tok)
}
