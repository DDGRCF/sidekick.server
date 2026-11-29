// Package writerlock mirrors lua/sidekick/cli/writer_lock.lua: the
// cross-process single-writer ownership scheme for provider conversations.
// Resume commands spawned through sidekick (nvim panel, workspace restore or
// the headless remote.lua launcher) are wrapped in `flock -n <lockfile> <cmd>`,
// so the kernel holds the lock for exactly the agent process lifetime. The
// bridge uses the checks here to resolve conversation ownership across mux and
// RPC sessions and to refuse duplicate resume spawns early.
package writerlock

import (
	"crypto/sha256"
	"encoding/hex"
	"os"
	"path/filepath"

	"golang.org/x/sys/unix"
)

// Path returns the lock file path for a conversation. Must match
// writer_lock.lua byte-for-byte: <stateDir>/writer-locks/<provider>-<sha256hex(convID)>.lock
func Path(stateDir, provider, convID string) string {
	sum := sha256.Sum256([]byte(convID))
	return filepath.Join(stateDir, "writer-locks", provider+"-"+hex.EncodeToString(sum[:])+".lock")
}

// Status reports whether a live writer holds the conversation lock.
// "unknown" is returned when the check itself cannot be performed.
func Status(stateDir, provider, convID string) string {
	if convID == "" || provider == "" {
		return "free"
	}
	return Held(Path(stateDir, provider, convID))
}

// Held tests the lock state of one file using flock(2) directly rather than
// the flock(1) binary: the kernel answers authoritatively either way, and the
// bridge must not depend on util-linux being installed.
func Held(path string) string {
	if _, err := os.Stat(path); err != nil {
		if os.IsNotExist(err) {
			return "free"
		}
		return "unknown"
	}
	f, err := os.Open(path)
	if err != nil {
		return "unknown"
	}
	defer func() { _ = f.Close() }()
	err = unix.Flock(int(f.Fd()), unix.LOCK_EX|unix.LOCK_NB)
	if err == nil {
		// Acquired: nobody holds it. Release at once — this is only a probe.
		_ = unix.Flock(int(f.Fd()), unix.LOCK_UN)
		return "free"
	}
	if err == unix.EWOULDBLOCK || err == unix.EAGAIN {
		return "active"
	}
	return "unknown"
}
