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
