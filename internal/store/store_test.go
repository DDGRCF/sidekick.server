package store

import (
	"context"
	"errors"
	"path/filepath"
	"testing"
	"time"
)

func openTestStore(t *testing.T) *Store {
	t.Helper()
	st, err := Open(filepath.Join(t.TempDir(), "relay.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = st.Close()
	})
	ctx := context.Background()
	if err := st.Migrate(ctx); err != nil {
		t.Fatal(err)
	}
	// Idempotent second migrate.
	if err := st.Migrate(ctx); err != nil {
		t.Fatalf("second Migrate failed: %v", err)
	}
	return st
}

func TestStoreCRUDAndTokenFamilyRevocation(t *testing.T) {
	st := openTestStore(t)
	ctx := context.Background()

	u, err := st.UpsertGitHubUser(ctx, "u1", 1001, "alice", "Alice", "https://example.com/a.png")
	if err != nil {
		t.Fatal(err)
	}
	if u.Login != "alice" || u.TOTPEnabled {
		t.Fatalf("unexpected user: %+v", u)
	}

	if err := st.SetUserTOTPSecret(ctx, u.ID, "SECRET"); err != nil {
		t.Fatal(err)
	}
	if err := st.EnableUserTOTP(ctx, u.ID, []string{"hash1", "hash2"}); err != nil {
		t.Fatal(err)
	}
	hashes, err := st.ListUnusedRecoveryHashes(ctx, u.ID)
	if err != nil || len(hashes) != 2 {
		t.Fatalf("hashes = %v, %v", hashes, err)
	}
	if err := st.MarkRecoveryCodeUsed(ctx, u.ID, "hash1"); err != nil {
		t.Fatal(err)
	}
	if err := st.MarkRecoveryCodeUsed(ctx, u.ID, "hash1"); !errors.Is(err, ErrUsed) {
		t.Fatalf("expected ErrUsed on replay, got %v", err)
	}

	exp := time.Now().Add(time.Hour).UnixMilli()
	if err := st.CreateRefreshToken(ctx, "rt1", u.ID, "fam1", "h1", "dev1", exp); err != nil {
		t.Fatal(err)
	}
	uid, devID, famID, err := st.RotateRefreshToken(ctx, "h1", "rt2", "h2", exp)
	if err != nil || uid != u.ID || devID != "dev1" || famID != "fam1" {
		t.Fatalf("RotateRefreshToken = (%q, %q, %q, %v)", uid, devID, famID, err)
	}
	// Reuse old token h1 -> ErrTokenReplay and h2 is revoked too!
	if _, _, _, err := st.RotateRefreshToken(ctx, "h1", "rt3", "h3", exp); !errors.Is(err, ErrTokenReplay) {
		t.Fatalf("expected ErrTokenReplay, got %v", err)
	}
	if _, _, _, err := st.RotateRefreshToken(ctx, "h2", "rt4", "h4", exp); !errors.Is(err, ErrTokenReplay) {
		t.Fatalf("expected family revoked for h2, got %v", err)
	}

	bridge, err := st.CreateDevice(ctx, Device{ID: "b1", UserID: u.ID, Kind: "bridge", Name: "laptop", Pubkey: "pkb"})
	if err != nil {
		t.Fatal(err)
	}
	phone, err := st.CreateDevice(ctx, Device{ID: "p1", UserID: u.ID, Kind: "phone", Name: "pixel", Pubkey: "pkp"})
	if err != nil {
		t.Fatal(err)
	}
	if err := st.CreateEnrollment(ctx, Enrollment{
		ID: "enr1", BridgeDeviceID: bridge.ID, UserCode: "123456", PollToken: "poll1", UserID: u.ID, ExpiresAt: exp,
	}); err != nil {
		t.Fatal(err)
	}
	enr, err := st.ApproveEnrollment(ctx, "", "123456", u.ID, phone)
	if err != nil || enr.PhoneDeviceID != phone.ID {
		t.Fatalf("ApproveEnrollment = (%+v, %v)", enr, err)
	}
	if err := st.RevokeDevice(ctx, u.ID, phone.ID); err != nil {
		t.Fatal(err)
	}
	devs, err := st.ListDevicesByUser(ctx, u.ID)
	if err != nil || len(devs) != 1 || devs[0].ID != bridge.ID {
		t.Fatalf("ListDevicesByUser = %+v, %v", devs, err)
	}

	if err := st.AddAuditEvent(ctx, u.ID, bridge.ID, "pair", "ok", "127.0.0.1"); err != nil {
		t.Fatal(err)
	}
	evs, err := st.ListAuditEvents(ctx, 10, 0)
	if err != nil || len(evs) != 1 || evs[0].Event != "pair" {
		t.Fatalf("ListAuditEvents = %+v, %v", evs, err)
	}
}
