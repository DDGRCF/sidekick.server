package runtime

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

// ToolBinaryName maps a canonical or alias tool name to its executable name.
func ToolBinaryName(tool string) string {
	canon := CanonicalTool(tool)
	if canon == "antigravity" {
		return "agy"
	}
	return canon
}

// ResolveToolBinary locates the executable for tool on PATH or in standard user
// install directories (~/.bun/bin, ~/.grok/bin, ~/.local/bin) when running under
// stripped service environments such as systemd --user.
func ResolveToolBinary(tool string) (string, error) {
	bin := ToolBinaryName(tool)
	if bin == "" {
		return "", exec.ErrNotFound
	}
	p, lookErr := exec.LookPath(bin)
	if lookErr == nil {
		return p, nil
	}
	if strings.ContainsRune(bin, os.PathSeparator) {
		return "", lookErr
	}
	var candidates []string
	if bun := strings.TrimSpace(os.Getenv("BUN_INSTALL")); bun != "" {
		candidates = append(candidates, filepath.Join(bun, "bin", bin))
	}
	home, herr := os.UserHomeDir()
	if herr == nil && home != "" {
		candidates = append(candidates, filepath.Join(home, ".bun", "bin", bin))
	}
	if grokHome := strings.TrimSpace(os.Getenv("GROK_HOME")); grokHome != "" {
		candidates = append(candidates, filepath.Join(grokHome, "bin", bin))
	}
	if herr == nil && home != "" {
		candidates = append(candidates,
			filepath.Join(home, ".grok", "bin", bin),
			filepath.Join(home, ".local", "bin", bin),
		)
	}
	for _, cand := range candidates {
		if info, statErr := os.Stat(cand); statErr == nil && !info.IsDir() && info.Mode()&0o111 != 0 {
			return cand, nil
		}
	}
	return "", lookErr
}
