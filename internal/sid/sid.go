// Package sid reimplements sidekick.nvim's session-id naming in Go.
// It must match lua/sidekick/cli/session/init.lua byte-for-byte.
package sid

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"os"
	"path/filepath"
	"strings"
)

// NormalizeCwd replicates
//
//	vim.fs.normalize(vim.fn.fnamemodify(cwd, ":p"))
//
// It expands a leading "~", makes the path absolute, cleans it, and strips a
// trailing slash (except for the filesystem root). Symlinks are not resolved.
func NormalizeCwd(cwd string) (string, error) {
	if cwd == "" {
		return "", errors.New("empty cwd")
	}
	if cwd == "~" || strings.HasPrefix(cwd, "~/") {
		home, err := os.UserHomeDir()
		if err != nil {
			return "", err
		}
		cwd = home + cwd[1:]
	}
	abs, err := filepath.Abs(cwd)
	if err != nil {
		return "", err
	}
	return filepath.Clean(abs), nil
}

// SID replicates
//
//	base = tool .. " " .. sha256hex(cwd):sub(1, 16 - #tool)
//	sid  = instance_id and (base .. " " .. instance_id) or base
//
// including Lua string.sub semantics for tools of length >= 16: a zero or
// negative length counts back from the end of the 64-char hex digest.
func SID(tool, cwd, instanceID string) (string, error) {
	if tool == "" {
		return "", errors.New("missing tool")
	}
	n, err := NormalizeCwd(cwd)
	if err != nil {
		return "", err
	}
	sum := sha256.Sum256([]byte(n))
	digest := hex.EncodeToString(sum[:])
	base := tool + " " + luaSub(digest, 1, 16-len(tool))
	if instanceID != "" {
		return base + " " + instanceID, nil
	}
	return base, nil
}

// Parsed holds the components of a sidekick session id.
type Parsed struct {
	Tool       string
	Hash       string
	InstanceID string
}

// Parse splits a sidekick session name ("<tool> <hash>[ <instance_id>]") into
// its components, validating the hash length and optional 8-hex instance id.
func Parse(name string) (Parsed, bool) {
	parts := strings.Split(name, " ")
	if len(parts) != 2 && len(parts) != 3 {
		return Parsed{}, false
	}
	tool, hash := parts[0], parts[1]
	if tool == "" {
		return Parsed{}, false
	}
	var wantHashLen int
	switch {
	case len(tool) < 16:
		wantHashLen = 16 - len(tool)
	case len(tool) == 16:
		wantHashLen = 0
	default:
		wantHashLen = max(64+1+(16-len(tool)), 0)
	}
	if len(hash) != wantHashLen || !isLowerHex(hash) {
		return Parsed{}, false
	}
	var iid string
	if len(parts) == 3 {
		iid = parts[2]
		if len(iid) != 8 || !isLowerHex(iid) {
			return Parsed{}, false
		}
	}
	return Parsed{Tool: tool, Hash: hash, InstanceID: iid}, true
}

func isLowerHex(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if (c < '0' || c > '9') && (c < 'a' || c > 'f') {
			return false
		}
	}
	return true
}

// luaSub implements Lua string.sub(s, i, j) on a 1-based string.
func luaSub(s string, i, j int) string {
	l := len(s)
	if i < 0 {
		i += l + 1
	}
	if i < 1 {
		i = 1
	}
	if j < 0 {
		j += l + 1
	}
	if j > l {
		j = l
	}
	if i > j {
		return ""
	}
	return s[i-1 : j]
}
