package bridge

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// resolveConvIDFromPID inspects open file descriptors of rootPID and its
// descendant processes on Linux (/proc/<pid>/fd) to recover the active
// conversation ID for resumed or unbound mux sessions without scanning full
// history indexes.
func resolveConvIDFromPID(tool string, rootPID int) string {
	if rootPID <= 0 {
		return ""
	}
	pids := collectDescendantPIDs(rootPID, 16)
	for _, pid := range pids {
		fdDir := fmt.Sprintf("/proc/%d/fd", pid)
		entries, err := os.ReadDir(fdDir)
		if err != nil {
			continue
		}
		for _, ent := range entries {
			target, err := os.Readlink(filepath.Join(fdDir, ent.Name()))
			if err != nil || target == "" {
				continue
			}
			if convID := extractConvIDFromFDPath(tool, target); convID != "" {
				return convID
			}
		}
	}
	return ""
}

func collectDescendantPIDs(rootPID, maxCount int) []int {
	if rootPID <= 0 || maxCount <= 0 {
		return nil
	}
	seen := map[int]bool{rootPID: true}
	queue := []int{rootPID}
	for i := 0; i < len(queue) && len(queue) < maxCount; i++ {
		pid := queue[i]
		taskDir := fmt.Sprintf("/proc/%d/task", pid)
		tasks, err := os.ReadDir(taskDir)
		if err != nil {
			continue
		}
		for _, t := range tasks {
			raw, err := os.ReadFile(filepath.Join(taskDir, t.Name(), "children"))
			if err != nil {
				continue
			}
			for _, f := range strings.Fields(string(raw)) {
				child, err := strconv.Atoi(f)
				if err != nil || child <= 0 || seen[child] {
					continue
				}
				seen[child] = true
				queue = append(queue, child)
				if len(queue) >= maxCount {
					return queue
				}
			}
		}
	}
	return queue
}

func extractConvIDFromFDPath(tool, target string) string {
	norm := strings.ToLower(strings.TrimSpace(tool))
	clean := filepath.ToSlash(strings.TrimSuffix(strings.TrimSpace(target), " (deleted)"))
	switch norm {
	case "antigravity", "agy":
		if strings.Contains(clean, "/.gemini/antigravity-cli/conversations/") {
			base := filepath.Base(clean)
			for _, suffix := range []string{".db-wal", ".db-shm", ".db"} {
				if strings.HasSuffix(base, suffix) {
					id := strings.TrimSuffix(base, suffix)
					if isSafeConvToken(id) {
						return id
					}
				}
			}
		}
		if strings.Contains(clean, "/.gemini/antigravity-cli/presence/") && strings.HasSuffix(clean, ".lock") {
			id := strings.TrimSuffix(filepath.Base(clean), ".lock")
			if isSafeConvToken(id) {
				return id
			}
		}
	case "pi":
		return extractUnderscoreJSONLID(clean, "/.pi/agent/sessions/")
	case "omp":
		return extractUnderscoreJSONLID(clean, "/.omp/agent/sessions/")
	case "grok":
		if idx := strings.Index(clean, "/.grok/sessions/"); idx >= 0 {
			rel := clean[idx+len("/.grok/sessions/"):]
			parts := strings.Split(rel, "/")
			if len(parts) >= 2 && isSafeConvToken(parts[1]) {
				return parts[1]
			}
		}
	case "claude":
		if strings.Contains(clean, "/.claude/projects/") && strings.HasSuffix(clean, ".jsonl") {
			stem := strings.TrimSuffix(filepath.Base(clean), ".jsonl")
			if isSafeConvToken(stem) {
				return stem
			}
		}
	case "codex":
		if strings.Contains(clean, "/.codex/sessions/") && strings.HasSuffix(clean, ".jsonl") {
			stem := strings.TrimSuffix(filepath.Base(clean), ".jsonl")
			if len(stem) > 36 {
				// Codex rollout files end with a 36-char UUID after a separator.
				tail := stem[len(stem)-36:]
				if strings.Count(tail, "-") == 4 && isSafeConvToken(tail) {
					return tail
				}
			}
			if isSafeConvToken(stem) {
				return stem
			}
		}
	}
	return ""
}

func extractUnderscoreJSONLID(clean, dirMarker string) string {
	if strings.Contains(clean, dirMarker) && strings.HasSuffix(clean, ".jsonl") {
		stem := strings.TrimSuffix(filepath.Base(clean), ".jsonl")
		if idx := strings.LastIndexByte(stem, '_'); idx >= 0 && idx+1 < len(stem) {
			stem = stem[idx+1:]
		}
		if isSafeConvToken(stem) {
			return stem
		}
	}
	return ""
}

func isSafeConvToken(id string) bool {
	if id == "" || id == "." || id == ".." || strings.ContainsAny(id, `/\ `) {
		return false
	}
	return true
}
