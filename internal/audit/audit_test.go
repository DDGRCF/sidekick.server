package audit

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

func TestLoggerAppendAndPermissions(t *testing.T) {
	path := filepath.Join(t.TempDir(), "sub", "audit.jsonl")
	l := New(path)

	secret := "super-secret-prompt-text"
	var wg sync.WaitGroup
	for i := 0; i < 10; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := l.Append(Record{
				DeviceID:   "dev-1",
				Action:     "input",
				SessionID:  "codex 59bb842411d",
				Bytes:      len(secret),
				DetailHash: HashDetail(secret),
				Allowed:    true,
			}); err != nil {
				t.Errorf("Append error: %v", err)
			}
		}()
	}
	wg.Wait()

	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("mode = %o, want 0600", info.Mode().Perm())
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(data), secret) {
		t.Fatal("audit log leaked plaintext secret")
	}
	lines := strings.Split(strings.TrimSpace(string(data)), "\n")
	if len(lines) != 10 {
		t.Fatalf("got %d lines, want 10", len(lines))
	}
	var rec Record
	if err := json.Unmarshal([]byte(lines[0]), &rec); err != nil {
		t.Fatal(err)
	}
	if rec.DetailHash != HashDetail(secret) || rec.Bytes != len(secret) || !rec.Allowed {
		t.Fatalf("unexpected record: %+v", rec)
	}
}
