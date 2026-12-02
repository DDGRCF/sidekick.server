package state

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

const (
	nativeEventsTailBytes = 64 * 1024
	nativeWorkingStaleAge = 15 * time.Minute
)

// NativeActivity summarizes the latest hook-derived activity for a mux session.
type NativeActivity struct {
	Activity   sidekickv1.SessionActivity
	StatusText string
	UpdatedMs  int64
}

// ReadNativeActivity inspects sidekick's native hook event logs under stateDir/events
// and returns the latest activity state for (tool, convID) when available.
func ReadNativeActivity(stateDir, tool, convID string, now time.Time) (NativeActivity, bool) {
	return ReadNativeActivityWithExtra(stateDir, tool, convID, nil, now)
}

// ReadNativeActivityWithExtra extends ReadNativeActivity with explicit sideband event log paths
// (such as a managed Pi session's control `.events.jsonl` file).
func ReadNativeActivityWithExtra(stateDir, tool, convID string, extraPaths []string, now time.Time) (NativeActivity, bool) {
	if (stateDir == "" && len(extraPaths) == 0) || (convID == "" && len(extraPaths) == 0) {
		return NativeActivity{}, false
	}
	tool = strings.ToLower(strings.TrimSpace(tool))
	prefixes := []string{tool}
	switch tool {
	case "antigravity":
		prefixes = append(prefixes, "agy")
	case "agy":
		prefixes = append(prefixes, "antigravity")
	}

	type candidate struct {
		path    string
		modTime time.Time
		shared  bool
	}
	var cands []candidate
	seen := make(map[string]bool)
	addCandidate := func(p string, shared bool) {
		p = strings.TrimSpace(p)
		if p == "" || seen[p] {
			return
		}
		seen[p] = true
		if info, err := os.Stat(p); err == nil && !info.IsDir() && info.Size() > 0 {
			cands = append(cands, candidate{path: p, modTime: info.ModTime(), shared: shared})
		}
	}

	for _, p := range extraPaths {
		addCandidate(p, false)
	}

	if stateDir != "" {
		eventsDir := filepath.Join(stateDir, "events")
		for _, p := range prefixes {
			if p == "" {
				continue
			}
			if convID != "" {
				addCandidate(filepath.Join(eventsDir, p+"-"+convID+".jsonl"), false)
				addCandidate(filepath.Join(eventsDir, p+"-"+convID+".events.jsonl"), false)
				if p == "pi" {
					addCandidate(filepath.Join(stateDir, "pi", convID+".events.jsonl"), false)
				}
			}
			addCandidate(filepath.Join(eventsDir, p+"-unknown.jsonl"), true)
		}
	}
	if len(cands) == 0 {
		return NativeActivity{}, false
	}
	sort.Slice(cands, func(i, j int) bool {
		return cands[i].modTime.After(cands[j].modTime)
	})

	for _, c := range cands {
		if act, ok := parseNativeActivityTail(c.path, c.modTime, convID, c.shared, now); ok {
			return act, true
		}
	}
	return NativeActivity{}, false
}

func parseNativeActivityTail(path string, modTime time.Time, convID string, filterByConv bool, now time.Time) (NativeActivity, bool) {
	f, err := os.Open(path)
	if err != nil {
		return NativeActivity{}, false
	}
	defer func() {
		_ = f.Close()
	}()

	info, err := f.Stat()
	if err != nil || info.Size() == 0 {
		return NativeActivity{}, false
	}
	size := info.Size()
	offset := int64(0)
	if size > nativeEventsTailBytes {
		offset = size - nativeEventsTailBytes
		if _, err := f.Seek(offset, io.SeekStart); err != nil {
			return NativeActivity{}, false
		}
	}
	buf, err := io.ReadAll(f)
	if err != nil {
		return NativeActivity{}, false
	}
	if offset > 0 {
		if idx := bytes.IndexByte(buf, '\n'); idx >= 0 {
			buf = buf[idx+1:]
		}
	}

	lines := bytes.Split(buf, []byte{'\n'})
	for i := len(lines) - 1; i >= 0; i-- {
		line := bytes.TrimSpace(lines[i])
		if len(line) == 0 {
			continue
		}
		var ev struct {
			HookEventName  string `json:"hookEventName"`
			HookEventName2 string `json:"hook_event_name"`
			Type           string `json:"type"`
			Event          string `json:"event"`
			ToolName       string `json:"toolName"`
			ToolName2      string `json:"tool_name"`
			ConversationID string `json:"conversationId"`
			SessionID      string `json:"sessionId"`
			SessionID2     string `json:"session_id"`
			Timestamp      any    `json:"timestamp"`
			TS             any    `json:"ts"`
		}
		if err := json.Unmarshal(line, &ev); err != nil {
			continue
		}
		if filterByConv {
			lineConv := firstNonEmpty(ev.ConversationID, ev.SessionID, ev.SessionID2)
			if lineConv != "" && lineConv != convID {
				continue
			}
		}
		name := firstNonEmpty(ev.HookEventName, ev.HookEventName2, ev.Type, ev.Event)
		if name == "" {
			continue
		}
		toolName := firstNonEmpty(ev.ToolName, ev.ToolName2)
		act, statusText, ok := classifyNativeEvent(name, toolName)
		if !ok {
			continue
		}
		rawTS := ev.Timestamp
		if rawTS == nil {
			rawTS = ev.TS
		}
		ts := parseNativeEventTimestamp(rawTS, modTime.UnixMilli())
		if act == sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING && ts > 0 && now.Sub(time.UnixMilli(ts)) > nativeWorkingStaleAge {
			act = sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE
			statusText = ""
		}
		return NativeActivity{
			Activity:   act,
			StatusText: statusText,
			UpdatedMs:  ts,
		}, true
	}
	return NativeActivity{}, false
}

func classifyNativeEvent(name, toolName string) (sidekickv1.SessionActivity, string, bool) {
	switch name {
	case "UserPromptSubmit", "user_prompt_submit",
		"PreToolUse", "pre_tool_use",
		"PostToolUse", "post_tool_use",
		"PreCompact", "pre_compact",
		"PreInvocation", "pre_invocation",
		"agent_start", "message_start", "toolcall_start",
		"tool_execution_start", "tool_execution_end", "ui_prompt_end",
		"beforeSubmitPrompt", "preToolUse", "postToolUse", "preCompact":
		if toolName != "" {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "运行 " + toolName, true
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "正在处理…", true
	case "PermissionRequest", "permission_request":
		if toolName != "" {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_APPROVAL, "申请执行 " + toolName, true
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_APPROVAL, "等待审批", true
	case "Notification", "notification", "ui_prompt_start", "extension_ui_request":
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WAITING_INPUT, "等待你的选择", true
	case "Stop", "stop",
		"agent_end", "agent_settled",
		"SessionStart", "SessionEnd", "session_start", "session_end",
		"sessionStart", "sessionEnd":
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_IDLE, "", true
	case "PostInvocation", "post_invocation":
		// Antigravity fires PostInvocation after an LLM invocation finishes, while
		// tool execution or the next planner step may still follow; Stop marks turn end.
		if toolName != "" {
			return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "运行 " + toolName, true
		}
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_WORKING, "执行工具中…", true
	default:
		return sidekickv1.SessionActivity_SESSION_ACTIVITY_UNSPECIFIED, "", false
	}
}

func parseNativeEventTimestamp(raw any, fallbackMs int64) int64 {
	switch v := raw.(type) {
	case string:
		s := strings.TrimSpace(v)
		if s == "" {
			return fallbackMs
		}
		if t, err := time.Parse(time.RFC3339Nano, s); err == nil {
			return t.UnixMilli()
		}
		if t, err := time.Parse(time.RFC3339, s); err == nil {
			return t.UnixMilli()
		}
		if n, err := strconv.ParseInt(s, 10, 64); err == nil && n > 0 {
			if n < 1_000_000_000_000 {
				return n * 1000
			}
			return n
		}
	case float64:
		if v > 0 {
			n := int64(v)
			if n < 1_000_000_000_000 {
				return n * 1000
			}
			return n
		}
	}
	return fallbackMs
}

func firstNonEmpty(vals ...string) string {
	for _, v := range vals {
		if s := strings.TrimSpace(v); s != "" {
			return s
		}
	}
	return ""
}
