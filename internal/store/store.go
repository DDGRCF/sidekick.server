// Package store manages the relay's SQLite database, migrations, and queries.
package store

import (
	"context"
	"database/sql"
	"embed"
	"errors"
	"fmt"
	"io/fs"
	"sort"
	"strings"
	"time"

	_ "modernc.org/sqlite" // register sqlite driver
)

//go:embed migrations/*.sql
var migrationsFS embed.FS

var (
	// ErrNotFound indicates a requested row was not found.
	ErrNotFound = errors.New("not found")
	// ErrExpired indicates a token or ticket has expired.
	ErrExpired = errors.New("expired")
	// ErrUsed indicates a single-use token or code was already consumed.
	ErrUsed = errors.New("already used")
	// ErrTokenReplay indicates a revoked refresh token was reused; the token family is revoked.
	ErrTokenReplay = errors.New("refresh token replay detected")
)

// Store wraps a SQLite database connection.
type Store struct {
	db *sql.DB
}

// Open opens (or creates) the SQLite database at path with WAL, busy_timeout, and foreign_keys enabled.
func Open(path string) (*Store, error) {
	dsn := path
	if path != ":memory:" && !strings.HasPrefix(path, "file:") {
		dsn = fmt.Sprintf("file:%s?_pragma=journal_mode(WAL)&_pragma=busy_timeout(5000)&_pragma=foreign_keys(1)", path)
	} else if path == ":memory:" {
		dsn = "file::memory:?cache=shared&_pragma=busy_timeout(5000)&_pragma=foreign_keys(1)"
	}
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, err
	}
	// Single writer connection prevents SQLITE_BUSY under concurrent Go tests while WAL serves readers.
	db.SetMaxOpenConns(1)
	return &Store{db: db}, nil
}

// Close closes the underlying database.
func (s *Store) Close() error {
	return s.db.Close()
}

// Migrate applies all unapplied embedded SQL migrations inside BEGIN IMMEDIATE transactions.
func (s *Store) Migrate(ctx context.Context) error {
	if _, err := s.db.ExecContext(ctx, `
		CREATE TABLE IF NOT EXISTS schema_migrations (
			version TEXT PRIMARY KEY,
			applied_at INTEGER NOT NULL
		)`); err != nil {
		return err
	}

	entries, err := fs.ReadDir(migrationsFS, "migrations")
	if err != nil {
		return err
	}
	var files []string
	for _, e := range entries {
		if !e.IsDir() && strings.HasSuffix(e.Name(), ".sql") {
			files = append(files, e.Name())
		}
	}
	sort.Strings(files)

	for _, name := range files {
		var count int
		if err := s.db.QueryRowContext(ctx, `SELECT COUNT(*) FROM schema_migrations WHERE version = ?`, name).Scan(&count); err != nil {
			return err
		}
		if count > 0 {
			continue
		}
		sqlBytes, err := fs.ReadFile(migrationsFS, "migrations/"+name)
		if err != nil {
			return err
		}
		conn, err := s.db.Conn(ctx)
		if err != nil {
			return err
		}
		if _, err := conn.ExecContext(ctx, `BEGIN IMMEDIATE`); err != nil {
			_ = conn.Close()
			return err
		}
		if _, err := conn.ExecContext(ctx, string(sqlBytes)); err != nil {
			_, _ = conn.ExecContext(ctx, `ROLLBACK`)
			_ = conn.Close()
			return fmt.Errorf("migration %s: %w", name, err)
		}
		if _, err := conn.ExecContext(ctx, `INSERT INTO schema_migrations(version, applied_at) VALUES(?, ?)`, name, time.Now().UnixMilli()); err != nil {
			_, _ = conn.ExecContext(ctx, `ROLLBACK`)
			_ = conn.Close()
			return err
		}
		if _, err := conn.ExecContext(ctx, `COMMIT`); err != nil {
			_, _ = conn.ExecContext(ctx, `ROLLBACK`)
			_ = conn.Close()
			return err
		}
		_ = conn.Close()
	}
	return nil
}

// User represents a relay account.
type User struct {
	ID          string
	GHID        int64
	Login       string
	DisplayName string
	AvatarURL   string
	TOTPSecret  string
	TOTPEnabled bool
	DisabledAt  *int64
	CreatedAt   int64
}

// Device represents a paired phone or bridge device.
type Device struct {
	ID           string `json:"id"`
	UserID       string `json:"user_id,omitempty"`
	Kind         string `json:"kind"`
	Name         string `json:"name"`
	Pubkey       string `json:"pubkey"`
	EnrollState  string `json:"enroll_state"`
	PushEndpoint string `json:"push_endpoint,omitempty"`
	PushKind     string `json:"push_kind,omitempty"`
	CreatedAt    int64  `json:"created_at"`
	LastSeenAt   int64  `json:"last_seen_at"`
	RevokedAt    *int64 `json:"revoked_at,omitempty"`
}

// Enrollment represents a pending or approved phone-to-bridge pairing request.
type Enrollment struct {
	ID             string
	BridgeDeviceID string
	UserCode       string
	PollToken      string
	UserID         string
	PhoneDeviceID  string
	PhonePubkey    string
	ExpiresAt      int64
	ApprovedAt     *int64
}

// AuditEvent is a relay security/lifecycle audit row.
type AuditEvent struct {
	ID       int64  `json:"id"`
	UserID   string `json:"user_id,omitempty"`
	DeviceID string `json:"device_id,omitempty"`
	Event    string `json:"event"`
	Detail   string `json:"detail,omitempty"`
	IP       string `json:"ip,omitempty"`
	TS       int64  `json:"ts"`
}

// UpsertGitHubUser creates or updates a user row keyed by gh_id.
func (s *Store) UpsertGitHubUser(ctx context.Context, id string, ghID int64, login, displayName, avatarURL string) (User, error) {
	now := time.Now().UnixMilli()
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO users (id, gh_id, login, display_name, avatar_url, created_at)
		VALUES (?, ?, ?, ?, ?, ?)
		ON CONFLICT(gh_id) DO UPDATE SET
			login = excluded.login,
			display_name = excluded.display_name,
			avatar_url = excluded.avatar_url`,
		id, ghID, login, displayName, avatarURL, now)
	if err != nil {
		return User{}, err
	}
	return s.GetUserByGHID(ctx, ghID)
}

func scanUser(row interface{ Scan(dest ...any) error }) (User, error) {
	var u User
	var totpSecret sql.NullString
	var totpEnabled int
	var disabledAt sql.NullInt64
	err := row.Scan(&u.ID, &u.GHID, &u.Login, &u.DisplayName, &u.AvatarURL, &totpSecret, &totpEnabled, &disabledAt, &u.CreatedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return User{}, ErrNotFound
	}
	if err != nil {
		return User{}, err
	}
	u.TOTPSecret = totpSecret.String
	u.TOTPEnabled = totpEnabled != 0
	if disabledAt.Valid {
		v := disabledAt.Int64
		u.DisabledAt = &v
	}
	return u, nil
}

// GetUserByID returns the user with id.
func (s *Store) GetUserByID(ctx context.Context, id string) (User, error) {
	row := s.db.QueryRowContext(ctx, `
		SELECT id, gh_id, login, display_name, avatar_url, totp_secret, totp_enabled, disabled_at, created_at
		FROM users WHERE id = ?`, id)
	return scanUser(row)
}

// GetUserByGHID returns the user with GitHub numeric id ghID.
func (s *Store) GetUserByGHID(ctx context.Context, ghID int64) (User, error) {
	row := s.db.QueryRowContext(ctx, `
		SELECT id, gh_id, login, display_name, avatar_url, totp_secret, totp_enabled, disabled_at, created_at
		FROM users WHERE gh_id = ?`, ghID)
	return scanUser(row)
}

// ListUsers returns all users ordered by created_at ascending.
func (s *Store) ListUsers(ctx context.Context) ([]User, error) {
	rows, err := s.db.QueryContext(ctx, `
		SELECT id, gh_id, login, display_name, avatar_url, totp_secret, totp_enabled, disabled_at, created_at
		FROM users ORDER BY created_at ASC`)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	var out []User
	for rows.Next() {
		u, err := scanUser(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, u)
	}
	return out, rows.Err()
}

// SetUserDisabled enables or disables a user account.
func (s *Store) SetUserDisabled(ctx context.Context, userID string, disabled bool) error {
	var val any
	if disabled {
		val = time.Now().UnixMilli()
	}
	res, err := s.db.ExecContext(ctx, `UPDATE users SET disabled_at = ? WHERE id = ?`, val, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrNotFound
	}
	return nil
}

// SetUserTOTPSecret stores a pending TOTP secret (totp_enabled remains 0 until confirmed).
func (s *Store) SetUserTOTPSecret(ctx context.Context, userID, secret string) error {
	res, err := s.db.ExecContext(ctx, `UPDATE users SET totp_secret = ?, totp_enabled = 0 WHERE id = ? AND totp_enabled = 0`, secret, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		if _, err := s.GetUserByID(ctx, userID); err == nil {
			return ErrUsed
		}
		return ErrNotFound
	}
	return nil
}

// EnableUserTOTP marks TOTP active for userID and replaces recovery code hashes atomically.
func (s *Store) EnableUserTOTP(ctx context.Context, userID string, recoveryHashes []string) error {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer func() {
		_ = tx.Rollback()
	}()
	res, err := tx.ExecContext(ctx, `UPDATE users SET totp_enabled = 1 WHERE id = ?`, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrNotFound
	}
	if _, err := tx.ExecContext(ctx, `DELETE FROM recovery_codes WHERE user_id = ?`, userID); err != nil {
		return err
	}
	for _, h := range recoveryHashes {
		if _, err := tx.ExecContext(ctx, `INSERT INTO recovery_codes(user_id, code_hash) VALUES(?, ?)`, userID, h); err != nil {
			return err
		}
	}
	return tx.Commit()
}

// ListUnusedRecoveryHashes returns unused bcrypt hashes for userID.
func (s *Store) ListUnusedRecoveryHashes(ctx context.Context, userID string) ([]string, error) {
	rows, err := s.db.QueryContext(ctx, `SELECT code_hash FROM recovery_codes WHERE user_id = ? AND used_at IS NULL`, userID)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	var out []string
	for rows.Next() {
		var h string
		if err := rows.Scan(&h); err != nil {
			return nil, err
		}
		out = append(out, h)
	}
	return out, rows.Err()
}

// MarkRecoveryCodeUsed marks a specific recovery code hash as used.
func (s *Store) MarkRecoveryCodeUsed(ctx context.Context, userID, codeHash string) error {
	res, err := s.db.ExecContext(ctx, `UPDATE recovery_codes SET used_at = ? WHERE user_id = ? AND code_hash = ? AND used_at IS NULL`,
		time.Now().UnixMilli(), userID, codeHash)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrUsed
	}
	return nil
}

// CreateOAuthState saves a one-time OAuth state.
func (s *Store) CreateOAuthState(ctx context.Context, state, redirectURI string, expiresAt int64) error {
	_, err := s.db.ExecContext(ctx, `INSERT INTO oauth_states(state, redirect_uri, expires_at) VALUES(?, ?, ?)`,
		state, redirectURI, expiresAt)
	return err
}

// ConsumeOAuthState atomically validates and marks an OAuth state used, returning its redirect_uri.
func (s *Store) ConsumeOAuthState(ctx context.Context, state string) (string, error) {
	var redirectURI string
	var expiresAt int64
	var usedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `SELECT redirect_uri, expires_at, used_at FROM oauth_states WHERE state = ?`, state).
		Scan(&redirectURI, &expiresAt, &usedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", err
	}
	if usedAt.Valid {
		return "", ErrUsed
	}
	if time.Now().UnixMilli() > expiresAt {
		return "", ErrExpired
	}
	res, err := s.db.ExecContext(ctx, `UPDATE oauth_states SET used_at = ? WHERE state = ? AND used_at IS NULL`,
		time.Now().UnixMilli(), state)
	if err != nil {
		return "", err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return "", ErrUsed
	}
	return redirectURI, nil
}

// CreateAuthCode stores a short-lived one-time code for mobile scheme exchange.
func (s *Store) CreateAuthCode(ctx context.Context, code, userID string, expiresAt int64) error {
	_, err := s.db.ExecContext(ctx, `INSERT INTO auth_codes(code, user_id, expires_at) VALUES(?, ?, ?)`,
		code, userID, expiresAt)
	return err
}

// ConsumeAuthCode validates and marks code as used, returning userID.
func (s *Store) ConsumeAuthCode(ctx context.Context, code string) (string, error) {
	var userID string
	var expiresAt int64
	var usedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `SELECT user_id, expires_at, used_at FROM auth_codes WHERE code = ?`, code).
		Scan(&userID, &expiresAt, &usedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", err
	}
	if usedAt.Valid {
		return "", ErrUsed
	}
	if time.Now().UnixMilli() > expiresAt {
		return "", ErrExpired
	}
	res, err := s.db.ExecContext(ctx, `UPDATE auth_codes SET used_at = ? WHERE code = ? AND used_at IS NULL`,
		time.Now().UnixMilli(), code)
	if err != nil {
		return "", err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return "", ErrUsed
	}
	return userID, nil
}

// CreateMFATicket creates a short-lived ticket pending TOTP verification.
func (s *Store) CreateMFATicket(ctx context.Context, ticket, userID string, expiresAt int64) error {
	_, err := s.db.ExecContext(ctx, `INSERT INTO mfa_tickets(ticket, user_id, expires_at) VALUES(?, ?, ?)`,
		ticket, userID, expiresAt)
	return err
}

// GetMFATicket returns the userID for a valid unused, unexpired MFA ticket without consuming it.
func (s *Store) GetMFATicket(ctx context.Context, ticket string) (string, error) {
	var userID string
	var expiresAt int64
	var usedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `SELECT user_id, expires_at, used_at FROM mfa_tickets WHERE ticket = ?`, ticket).
		Scan(&userID, &expiresAt, &usedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", err
	}
	if usedAt.Valid {
		return "", ErrUsed
	}
	if time.Now().UnixMilli() > expiresAt {
		return "", ErrExpired
	}
	return userID, nil
}

// ConsumeMFATicket atomically marks ticket used and returns its userID.
func (s *Store) ConsumeMFATicket(ctx context.Context, ticket string) (string, error) {
	userID, err := s.GetMFATicket(ctx, ticket)
	if err != nil {
		return "", err
	}
	res, err := s.db.ExecContext(ctx, `UPDATE mfa_tickets SET used_at = ? WHERE ticket = ? AND used_at IS NULL`,
		time.Now().UnixMilli(), ticket)
	if err != nil {
		return "", err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return "", ErrUsed
	}
	return userID, nil
}

// DeviceCode represents an RFC 8628 CLI device authorization record.
type DeviceCode struct {
	DeviceCode string
	UserCode   string
	UserID     string
	IntervalS  int
	ExpiresAt  int64
	ApprovedAt *int64
}

// CreateDeviceCode inserts a new pending CLI login device code.
func (s *Store) CreateDeviceCode(ctx context.Context, deviceCode, userCode string, intervalS int, expiresAt int64) error {
	_, err := s.db.ExecContext(ctx, `INSERT INTO device_codes(device_code, user_code, interval_s, expires_at) VALUES(?, ?, ?, ?)`,
		deviceCode, userCode, intervalS, expiresAt)
	return err
}

// GetDeviceCode retrieves a device code by device_code.
func (s *Store) GetDeviceCode(ctx context.Context, deviceCode string) (DeviceCode, error) {
	var dc DeviceCode
	var userID sql.NullString
	var approvedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `
		SELECT device_code, user_code, user_id, interval_s, expires_at, approved_at
		FROM device_codes WHERE device_code = ?`, deviceCode).
		Scan(&dc.DeviceCode, &dc.UserCode, &userID, &dc.IntervalS, &dc.ExpiresAt, &approvedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return DeviceCode{}, ErrNotFound
	}
	if err != nil {
		return DeviceCode{}, err
	}
	dc.UserID = userID.String
	if approvedAt.Valid {
		v := approvedAt.Int64
		dc.ApprovedAt = &v
	}
	return dc, nil
}

// ApproveDeviceCode approves a pending user_code for userID.
func (s *Store) ApproveDeviceCode(ctx context.Context, userCode, userID string) error {
	var expiresAt int64
	var approvedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `SELECT expires_at, approved_at FROM device_codes WHERE user_code = ?`, userCode).
		Scan(&expiresAt, &approvedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return ErrNotFound
	}
	if err != nil {
		return err
	}
	if approvedAt.Valid {
		return ErrUsed
	}
	if time.Now().UnixMilli() > expiresAt {
		return ErrExpired
	}
	res, err := s.db.ExecContext(ctx, `UPDATE device_codes SET user_id = ?, approved_at = ? WHERE user_code = ? AND approved_at IS NULL`,
		userID, time.Now().UnixMilli(), userCode)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrUsed
	}
	return nil
}

// ConsumeApprovedDeviceCode deletes or marks consumed an approved device_code when issuing tokens.
func (s *Store) ConsumeApprovedDeviceCode(ctx context.Context, deviceCode string) (DeviceCode, error) {
	dc, err := s.GetDeviceCode(ctx, deviceCode)
	if err != nil {
		return DeviceCode{}, err
	}
	if time.Now().UnixMilli() > dc.ExpiresAt {
		return DeviceCode{}, ErrExpired
	}
	if dc.ApprovedAt == nil || dc.UserID == "" {
		return dc, nil
	}
	res, err := s.db.ExecContext(ctx, `DELETE FROM device_codes WHERE device_code = ? AND approved_at IS NOT NULL`, deviceCode)
	if err != nil {
		return DeviceCode{}, err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return DeviceCode{}, ErrUsed
	}
	return dc, nil
}

// CreateRefreshToken inserts a hashed refresh token in familyID.
func (s *Store) CreateRefreshToken(ctx context.Context, id, userID, familyID, tokenHash, deviceID string, expiresAt int64) error {
	var dev any
	if deviceID != "" {
		dev = deviceID
	}
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO refresh_tokens(id, user_id, family_id, token_hash, device_id, expires_at)
		VALUES(?, ?, ?, ?, ?, ?)`,
		id, userID, familyID, tokenHash, dev, expiresAt)
	return err
}

// RotateRefreshToken verifies oldHash, revokes it, and inserts newHash in the same family.
// If oldHash was already revoked, the entire family is revoked and ErrTokenReplay is returned.
func (s *Store) RotateRefreshToken(ctx context.Context, oldHash, newID, newHash string, newExpiresAt int64) (userID, deviceID, familyID string, err error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return "", "", "", err
	}
	defer func() {
		_ = tx.Rollback()
	}()

	var dev sql.NullString
	var expiresAt int64
	var revokedAt sql.NullInt64
	err = tx.QueryRowContext(ctx, `
		SELECT user_id, family_id, device_id, expires_at, revoked_at
		FROM refresh_tokens WHERE token_hash = ?`, oldHash).
		Scan(&userID, &familyID, &dev, &expiresAt, &revokedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return "", "", "", ErrNotFound
	}
	if err != nil {
		return "", "", "", err
	}
	now := time.Now().UnixMilli()
	if revokedAt.Valid {
		// Replay detected: revoke entire token family and commit the revocation!
		if _, rerr := tx.ExecContext(ctx, `UPDATE refresh_tokens SET revoked_at = COALESCE(revoked_at, ?) WHERE family_id = ?`, now, familyID); rerr != nil {
			return "", "", "", rerr
		}
		if cerr := tx.Commit(); cerr != nil {
			return "", "", "", cerr
		}
		return "", "", "", ErrTokenReplay
	}
	if now > expiresAt {
		return "", "", "", ErrExpired
	}
	if _, err := tx.ExecContext(ctx, `UPDATE refresh_tokens SET revoked_at = ? WHERE token_hash = ?`, now, oldHash); err != nil {
		return "", "", "", err
	}
	if _, err := tx.ExecContext(ctx, `
		INSERT INTO refresh_tokens(id, user_id, family_id, token_hash, device_id, expires_at)
		VALUES(?, ?, ?, ?, ?, ?)`,
		newID, userID, familyID, newHash, dev, newExpiresAt); err != nil {
		return "", "", "", err
	}
	if err := tx.Commit(); err != nil {
		return "", "", "", err
	}
	return userID, dev.String, familyID, nil
}

// RevokeRefreshFamilyByTokenHash revokes all tokens belonging to the family of tokenHash.
func (s *Store) RevokeRefreshFamilyByTokenHash(ctx context.Context, tokenHash string) error {
	var familyID string
	err := s.db.QueryRowContext(ctx, `SELECT family_id FROM refresh_tokens WHERE token_hash = ?`, tokenHash).Scan(&familyID)
	if errors.Is(err, sql.ErrNoRows) {
		return nil
	}
	if err != nil {
		return err
	}
	_, err = s.db.ExecContext(ctx, `UPDATE refresh_tokens SET revoked_at = COALESCE(revoked_at, ?) WHERE family_id = ?`,
		time.Now().UnixMilli(), familyID)
	return err
}

// CreateDevice registers a phone or bridge device for userID.
func (s *Store) CreateDevice(ctx context.Context, d Device) (Device, error) {
	now := time.Now().UnixMilli()
	if d.CreatedAt == 0 {
		d.CreatedAt = now
	}
	if d.LastSeenAt == 0 {
		d.LastSeenAt = now
	}
	if d.EnrollState == "" {
		d.EnrollState = "registered"
	}
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO devices(id, user_id, kind, name, pubkey, enroll_state, created_at, last_seen_at)
		VALUES(?, ?, ?, ?, ?, ?, ?, ?)`,
		d.ID, d.UserID, d.Kind, d.Name, d.Pubkey, d.EnrollState, d.CreatedAt, d.LastSeenAt)
	if err != nil {
		return Device{}, err
	}
	return d, nil
}

func scanDevice(row interface{ Scan(dest ...any) error }) (Device, error) {
	var d Device
	var userID sql.NullString
	var pushEndpoint sql.NullString
	var pushKind sql.NullString
	var revokedAt sql.NullInt64
	err := row.Scan(&d.ID, &userID, &d.Kind, &d.Name, &d.Pubkey, &d.EnrollState, &pushEndpoint, &pushKind, &d.CreatedAt, &d.LastSeenAt, &revokedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return Device{}, ErrNotFound
	}
	if err != nil {
		return Device{}, err
	}
	d.UserID = userID.String
	d.PushEndpoint = pushEndpoint.String
	d.PushKind = pushKind.String
	if revokedAt.Valid {
		v := revokedAt.Int64
		d.RevokedAt = &v
	}
	return d, nil
}

// GetDevice fetches a device by id.
func (s *Store) GetDevice(ctx context.Context, id string) (Device, error) {
	row := s.db.QueryRowContext(ctx, `
		SELECT id, user_id, kind, name, pubkey, enroll_state, push_endpoint, push_kind, created_at, last_seen_at, revoked_at
		FROM devices WHERE id = ?`, id)
	return scanDevice(row)
}

// ListDevicesByUser lists non-revoked devices belonging to userID.
func (s *Store) ListDevicesByUser(ctx context.Context, userID string) ([]Device, error) {
	rows, err := s.db.QueryContext(ctx, `
		SELECT id, user_id, kind, name, pubkey, enroll_state, push_endpoint, push_kind, created_at, last_seen_at, revoked_at
		FROM devices WHERE user_id = ? AND revoked_at IS NULL ORDER BY created_at DESC`, userID)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	var out []Device
	for rows.Next() {
		d, err := scanDevice(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, d)
	}
	return out, rows.Err()
}

// SetDevicePush stores the offline push endpoint and kind for a user's phone device.
func (s *Store) SetDevicePush(ctx context.Context, userID, deviceID, endpoint, kind string) error {
	res, err := s.db.ExecContext(ctx, `
		UPDATE devices
		SET push_endpoint = ?, push_kind = ?
		WHERE id = ? AND user_id = ? AND kind = 'phone' AND revoked_at IS NULL`,
		endpoint, kind, deviceID, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrNotFound
	}
	return nil
}

// ClearDevicePush clears offline push registration for a user's device.
func (s *Store) ClearDevicePush(ctx context.Context, userID, deviceID string) error {
	res, err := s.db.ExecContext(ctx, `
		UPDATE devices
		SET push_endpoint = '', push_kind = ''
		WHERE id = ? AND user_id = ? AND revoked_at IS NULL`,
		deviceID, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrNotFound
	}
	return nil
}

// ListPushTargetsForUser returns non-revoked phone devices with configured push endpoints.
func (s *Store) ListPushTargetsForUser(ctx context.Context, userID string) ([]Device, error) {
	rows, err := s.db.QueryContext(ctx, `
		SELECT id, user_id, kind, name, pubkey, enroll_state, push_endpoint, push_kind, created_at, last_seen_at, revoked_at
		FROM devices
		WHERE user_id = ? AND kind = 'phone' AND revoked_at IS NULL AND push_endpoint != ''`, userID)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	var out []Device
	for rows.Next() {
		d, err := scanDevice(rows)
		if err != nil {
			return nil, err
		}
		out = append(out, d)
	}
	return out, rows.Err()
}

// TouchDevice updates last_seen_at for id.
func (s *Store) TouchDevice(ctx context.Context, id string) error {
	_, err := s.db.ExecContext(ctx, `UPDATE devices SET last_seen_at = ? WHERE id = ?`, time.Now().UnixMilli(), id)
	return err
}

// RevokeDevice marks a device belonging to userID as revoked.
func (s *Store) RevokeDevice(ctx context.Context, userID, deviceID string) error {
	res, err := s.db.ExecContext(ctx, `UPDATE devices SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? AND user_id = ?`,
		time.Now().UnixMilli(), deviceID, userID)
	if err != nil {
		return err
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return ErrNotFound
	}
	return nil
}

// CreateEnrollment creates a pending bridge enrollment.
func (s *Store) CreateEnrollment(ctx context.Context, e Enrollment) error {
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO enrollments(id, bridge_device_id, user_code, poll_token, user_id, expires_at)
		VALUES(?, ?, ?, ?, ?, ?)`,
		e.ID, e.BridgeDeviceID, e.UserCode, e.PollToken, e.UserID, e.ExpiresAt)
	return err
}

// GetEnrollmentByPollToken fetches an enrollment by poll_token.
func (s *Store) GetEnrollmentByPollToken(ctx context.Context, pollToken string) (Enrollment, error) {
	var e Enrollment
	var userID, phoneID, phonePK sql.NullString
	var approvedAt sql.NullInt64
	err := s.db.QueryRowContext(ctx, `
		SELECT id, bridge_device_id, user_code, poll_token, user_id, phone_device_id, phone_pubkey, expires_at, approved_at
		FROM enrollments WHERE poll_token = ?`, pollToken).
		Scan(&e.ID, &e.BridgeDeviceID, &e.UserCode, &e.PollToken, &userID, &phoneID, &phonePK, &e.ExpiresAt, &approvedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return Enrollment{}, ErrNotFound
	}
	if err != nil {
		return Enrollment{}, err
	}
	e.UserID = userID.String
	e.PhoneDeviceID = phoneID.String
	e.PhonePubkey = phonePK.String
	if approvedAt.Valid {
		v := approvedAt.Int64
		e.ApprovedAt = &v
	}
	return e, nil
}

// ApproveEnrollment approves an enrollment matching enrollID or userCode for userID + phoneDevice.
func (s *Store) ApproveEnrollment(ctx context.Context, enrollID, userCode, userID string, phone Device) (Enrollment, error) {
	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return Enrollment{}, err
	}
	defer func() {
		_ = tx.Rollback()
	}()

	var e Enrollment
	var eUserID sql.NullString
	var approvedAt sql.NullInt64
	var query string
	var arg string
	if enrollID != "" {
		query = `SELECT id, bridge_device_id, user_code, poll_token, user_id, expires_at, approved_at FROM enrollments WHERE id = ?`
		arg = enrollID
	} else {
		query = `SELECT id, bridge_device_id, user_code, poll_token, user_id, expires_at, approved_at FROM enrollments WHERE user_code = ?`
		arg = userCode
	}
	err = tx.QueryRowContext(ctx, query, arg).Scan(&e.ID, &e.BridgeDeviceID, &e.UserCode, &e.PollToken, &eUserID, &e.ExpiresAt, &approvedAt)
	if errors.Is(err, sql.ErrNoRows) {
		return Enrollment{}, ErrNotFound
	}
	if err != nil {
		return Enrollment{}, err
	}
	if approvedAt.Valid {
		return Enrollment{}, ErrUsed
	}
	if time.Now().UnixMilli() > e.ExpiresAt {
		return Enrollment{}, ErrExpired
	}
	if eUserID.Valid && eUserID.String != "" && eUserID.String != userID {
		return Enrollment{}, ErrNotFound
	}

	now := time.Now().UnixMilli()
	if _, err := tx.ExecContext(ctx, `
		UPDATE enrollments SET user_id = ?, phone_device_id = ?, phone_pubkey = ?, approved_at = ?
		WHERE id = ? AND approved_at IS NULL`,
		userID, phone.ID, phone.Pubkey, now, e.ID); err != nil {
		return Enrollment{}, err
	}
	if _, err := tx.ExecContext(ctx, `UPDATE devices SET enroll_state = 'paired' WHERE id IN (?, ?)`, e.BridgeDeviceID, phone.ID); err != nil {
		return Enrollment{}, err
	}
	if err := tx.Commit(); err != nil {
		return Enrollment{}, err
	}
	e.UserID = userID
	e.PhoneDeviceID = phone.ID
	e.PhonePubkey = phone.Pubkey
	e.ApprovedAt = &now
	return e, nil
}

// AddAuditEvent appends an audit_events row.
func (s *Store) AddAuditEvent(ctx context.Context, userID, deviceID, event, detail, ip string) error {
	var uid, did any
	if userID != "" {
		uid = userID
	}
	if deviceID != "" {
		did = deviceID
	}
	_, err := s.db.ExecContext(ctx, `
		INSERT INTO audit_events(user_id, device_id, event, detail, ip, ts)
		VALUES(?, ?, ?, ?, ?, ?)`,
		uid, did, event, detail, ip, time.Now().UnixMilli())
	return err
}

// ListAuditEvents returns paginated audit events ordered newest first.
func (s *Store) ListAuditEvents(ctx context.Context, limit, offset int) ([]AuditEvent, error) {
	if limit <= 0 || limit > 200 {
		limit = 50
	}
	if offset < 0 {
		offset = 0
	}
	rows, err := s.db.QueryContext(ctx, `
		SELECT id, COALESCE(user_id, ''), COALESCE(device_id, ''), event, detail, ip, ts
		FROM audit_events ORDER BY id DESC LIMIT ? OFFSET ?`, limit, offset)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	var out []AuditEvent
	for rows.Next() {
		var ev AuditEvent
		if err := rows.Scan(&ev.ID, &ev.UserID, &ev.DeviceID, &ev.Event, &ev.Detail, &ev.IP, &ev.TS); err != nil {
			return nil, err
		}
		out = append(out, ev)
	}
	return out, rows.Err()
}

// UserActivity summarizes one user's audit footprint.
type UserActivity struct {
	UserID   string
	LastSeen int64
	Events   int64
}

// UserActivityByUser aggregates audit_events per user, newest activity included.
func (s *Store) UserActivityByUser(ctx context.Context) (map[string]UserActivity, error) {
	rows, err := s.db.QueryContext(ctx, `
		SELECT user_id, MAX(ts) AS last_seen, COUNT(*) AS events
		FROM audit_events
		WHERE user_id IS NOT NULL
		GROUP BY user_id`)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	out := make(map[string]UserActivity)
	for rows.Next() {
		var a UserActivity
		if err := rows.Scan(&a.UserID, &a.LastSeen, &a.Events); err != nil {
			return nil, err
		}
		out[a.UserID] = a
	}
	return out, rows.Err()
}

// AuditEventCount is one row of the audit activity histogram.
type AuditEventCount struct {
	TS    int64
	Event string
}

// AuditEventCountsSince returns (ts, event) pairs at or after fromMs, oldest first.
// The caller buckets them; rows are capped by limit to bound memory.
func (s *Store) AuditEventCountsSince(ctx context.Context, fromMs int64, limit int) ([]AuditEventCount, error) {
	if limit <= 0 || limit > 20000 {
		limit = 20000
	}
	rows, err := s.db.QueryContext(ctx, `
		SELECT ts, event FROM audit_events
		WHERE ts >= ?
		ORDER BY ts ASC
		LIMIT ?`, fromMs, limit)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()
	out := make([]AuditEventCount, 0, 256)
	for rows.Next() {
		var e AuditEventCount
		if err := rows.Scan(&e.TS, &e.Event); err != nil {
			return nil, err
		}
		out = append(out, e)
	}
	return out, rows.Err()
}
