package writerlock

import (
	"os"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

func TestStatusFreeActiveUnknown(t *testing.T) {
	dir := t.TempDir()
	if got := Status(dir, "devin", "conv-1"); got != "free" {
		t.Fatalf("missing lock file must be free, got %q", got)
	}
	path := Path(dir, "devin", "conv-1")
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	_ = f.Close()
	if got := Status(dir, "devin", "conv-1"); got != "free" {
		t.Fatalf("unheld lock file must be free, got %q", got)
	}

	// Hold the lock from this process.
	hold, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		_ = hold.Close()
	}()
	if err := unix.Flock(int(hold.Fd()), unix.LOCK_EX|unix.LOCK_NB); err != nil {
		t.Fatalf("acquire: %v", err)
	}
	if got := Status(dir, "devin", "conv-1"); got != "active" {
		t.Fatalf("held lock must be active, got %q", got)
	}
	if err := unix.Flock(int(hold.Fd()), unix.LOCK_UN); err != nil {
		t.Fatal(err)
	}
	if got := Status(dir, "devin", "conv-1"); got != "free" {
		t.Fatalf("released lock must be free, got %q", got)
	}
}

func TestHeldByChildProcess(t *testing.T) {
	dir := t.TempDir()
	path := Path(dir, "devin", "conv-2")
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	// Simulate the wrapped agent: flock -n <path> sleep …
	cmd := exec.Command("flock", "-n", path, "sleep", "5")
	if err := cmd.Start(); err != nil {
		t.Skipf("flock binary unavailable: %v", err)
	}
	defer func() { _ = cmd.Process.Kill(); _, _ = cmd.Process.Wait() }()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if Status(dir, "devin", "conv-2") == "active" {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
	t.Fatal("child-held lock never reported active")
}

func TestPathMatchesLuaScheme(t *testing.T) {
	// lua: <stateDir>/writer-locks/<provider>-<sha256hex(convID)>.lock
	got := Path("/state", "devin", "abc")
	wantPrefix := "/state/writer-locks/devin-"
	if len(got) < len(wantPrefix) || got[:len(wantPrefix)] != wantPrefix {
		t.Fatalf("path %q missing prefix %q", got, wantPrefix)
	}
	if filepath.Ext(got) != ".lock" {
		t.Fatalf("path %q missing .lock suffix", got)
	}
	// sha256 hex is 64 chars
	base := filepath.Base(got)
	if len(base) != len("devin-")+64+len(".lock") {
		t.Fatalf("unexpected lock filename length: %q", base)
	}
}
