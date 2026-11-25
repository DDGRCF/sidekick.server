// Package audit records remote actions in an append-only JSONL log without
// ever storing plaintext input or keystrokes.
package audit

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"sync"
	"time"
)

// Record represents a single audited remote action.
type Record struct {
	TS         time.Time `json:"ts"`
	DeviceID   string    `json:"device_id,omitempty"`
	Action     string    `json:"action"`
	SessionID  string    `json:"session_id,omitempty"`
	Bytes      int       `json:"bytes,omitempty"`
	DetailHash string    `json:"detail_hash,omitempty"`
	Allowed    bool      `json:"allowed"`
	Reason     string    `json:"reason,omitempty"`
}

// Logger writes audit records to a 0600 JSONL file.
type Logger struct {
	mu   sync.Mutex
	path string
}

// New creates an audit Logger targeting path (no-op if path is empty).
func New(path string) *Logger {
	return &Logger{path: path}
}

// HashDetail returns the lowercase SHA-256 hex digest of s.
func HashDetail(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:])
}

// Append writes rec as a single JSON line.
func (l *Logger) Append(rec Record) error {
	if l == nil || l.path == "" {
		return nil
	}
	if rec.TS.IsZero() {
		rec.TS = time.Now().UTC()
	}
	line, err := json.Marshal(rec)
	if err != nil {
		return err
	}
	line = append(line, '\n')

	l.mu.Lock()
	defer l.mu.Unlock()

	if err := os.MkdirAll(filepath.Dir(l.path), 0o700); err != nil {
		return err
	}
	f, err := os.OpenFile(l.path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		return err
	}
	defer func() {
		_ = f.Close()
	}()
	_, err = f.Write(line)
	return err
}
