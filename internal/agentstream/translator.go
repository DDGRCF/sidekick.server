// Package agentstream translates each supported AI coding agent's native
// structured protocol/transcript events (Pi, Codex, Claude, Antigravity/agy, Devin)
// into normalized Chat Message and StreamingDraft events — strictly isolated from
// raw PTY/tmux terminal screen output.
package agentstream

import (
	"context"
	"encoding/json"
	"fmt"
	"path/filepath"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/DDGRCF/sidekick.server/internal/history"
)

// Event is one structured conversation update emitted by a per-agent adapter.
// Exactly one of Message, Draft, Reset, or Err is populated.
type Event struct {
	Message *sidekickv1.Message
	Draft   *sidekickv1.StreamingDraft
	Reset   bool
	Err     error
}

// WatchRequest carries the resolved conversation handle and optional metadata
// needed by a per-agent live adapter.
type WatchRequest struct {
	Handle      history.Handle
	Parser      history.Parser
	StateDir    string
	ControlPath string
}

// Adapter translates a single agent's native structured stream into normalized Events.
type Adapter interface {
	Tool() string
	Watch(ctx context.Context, req WatchRequest) (<-chan Event, error)
}

// Registry maps canonical tool names (plus aliases like "agy") to Adapters.
type Registry struct {
	adapters map[string]Adapter
}

// NewRegistry returns a Registry populated with native structured adapters for
// all 5 supported agents: pi, codex, claude, antigravity (agy), and devin.
func NewRegistry() *Registry {
	r := &Registry{adapters: make(map[string]Adapter, 6)}
	r.Register(PiAdapter{})
	r.Register(CodexAdapter{})
	r.Register(ClaudeAdapter{})
	r.Register(AntigravityAdapter{})
	r.Register(DevinAdapter{})
	return r
}

// Register adds adapter under its canonical tool name.
func (r *Registry) Register(a Adapter) {
	if a == nil {
		return
	}
	r.adapters[CanonicalTool(a.Tool())] = a
}

// CanonicalTool normalizes agent names and aliases ("agy" -> "antigravity").
func CanonicalTool(tool string) string {
	t := strings.ToLower(strings.TrimSpace(tool))
	if t == "agy" {
		return "antigravity"
	}
	return t
}

// Adapter returns the native structured adapter for tool, if supported.
func (r *Registry) Adapter(tool string) (Adapter, bool) {
	if r == nil {
		return nil, false
	}
	a, ok := r.adapters[CanonicalTool(tool)]
	return a, ok
}

// Watch starts the native structured adapter for tool.
func (r *Registry) Watch(ctx context.Context, tool string, req WatchRequest) (<-chan Event, error) {
	a, ok := r.Adapter(tool)
	if !ok {
		return nil, fmt.Errorf("agentstream: unsupported tool %q", tool)
	}
	return a.Watch(ctx, req)
}

func messageHasText(m *sidekickv1.Message) bool {
	if m == nil {
		return false
	}
	for _, p := range m.GetParts() {
		if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.GetText()) != "" {
			return true
		}
	}
	return false
}

func formatRunningToolStatus(m *sidekickv1.Message) string {
	if m == nil {
		return ""
	}
	for _, p := range m.GetParts() {
		tc := p.GetToolCall()
		if tc == nil {
			continue
		}
		if tc.GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING &&
			tc.GetStatus() != sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING {
			continue
		}
		name := strings.TrimSpace(tc.GetName())
		if name == "" {
			name = "tool"
		}
		target := extractToolDraftTarget(tc.GetInputJson())
		if target != "" {
			return "正在运行 " + name + " · " + target + "…"
		}
		return "正在运行 " + name + "…"
	}
	return ""
}

func extractToolDraftTarget(rawJSON string) string {
	rawJSON = strings.TrimSpace(rawJSON)
	if !strings.HasPrefix(rawJSON, "{") {
		return ""
	}
	var obj map[string]any
	if json.Unmarshal([]byte(rawJSON), &obj) != nil {
		return ""
	}
	for _, key := range []string{"toolSummary", "Path", "path", "file_path", "CommandLine", "command", "cmd", "pattern", "query", "Description"} {
		v, ok := obj[key]
		if !ok {
			continue
		}
		s, ok := v.(string)
		if !ok {
			continue
		}
		s = strings.TrimSpace(s)
		if s == "" {
			continue
		}
		if key == "Path" || key == "path" || key == "file_path" {
			s = filepath.Base(s)
		}
		if firstLine, _, hasNL := strings.Cut(s, "\n"); hasNL {
			s = strings.TrimSpace(firstLine)
		}
		rs := []rune(s)
		if len(rs) > 28 {
			s = string(rs[:27]) + "…"
		}
		return s
	}
	return ""
}

func messageHasInteractiveQuestion(m *sidekickv1.Message) bool {
	if m == nil {
		return false
	}
	for _, p := range m.GetParts() {
		if tc := p.GetToolCall(); tc != nil {
			n := strings.ToLower(strings.TrimSpace(tc.GetName()))
			if n == "ask_user_question" || n == "askuserquestion" || n == "ask_question" {
				return true
			}
		}
	}
	return false
}

func messageHasNonQuestionToolCall(m *sidekickv1.Message) bool {
	if m == nil {
		return false
	}
	for _, p := range m.GetParts() {
		if tc := p.GetToolCall(); tc != nil {
			n := strings.ToLower(strings.TrimSpace(tc.GetName()))
			if n != "ask_user_question" && n != "askuserquestion" && n != "ask_question" {
				return true
			}
		}
	}
	return false
}

// inferDraftDetails derives a structured active/idle draft (including a concise status label)
// solely from committed native conversation messages.
func inferDraftDetails(m *sidekickv1.Message, defaultModel string) (bool, *sidekickv1.StreamingDraft) {
	if m == nil {
		return false, nil
	}
	model := m.GetModel()
	if model == "" {
		model = defaultModel
	}
	makeDraft := func(active bool, status string) *sidekickv1.StreamingDraft {
		return &sidekickv1.StreamingDraft{
			Active: active,
			Model:  model,
			Status: status,
		}
	}
	switch m.GetRole() {
	case sidekickv1.Role_ROLE_USER:
		return true, makeDraft(true, "思考中…")
	case sidekickv1.Role_ROLE_TOOL:
		return true, makeDraft(true, "思考下一步…")
	case sidekickv1.Role_ROLE_ASSISTANT:
		if messageHasInteractiveQuestion(m) {
			return true, makeDraft(false, "")
		}
		if runningStatus := formatRunningToolStatus(m); runningStatus != "" {
			return true, makeDraft(true, runningStatus)
		}
		if messageHasNonQuestionToolCall(m) {
			// Assistant invoked a tool (even with brief narration text before it):
			// keep the turn active so consecutive steps stay unified.
			return true, makeDraft(true, "执行工具中…")
		}
		if messageHasText(m) {
			return true, makeDraft(false, "")
		}
		// Thinking-only assistant message means turn is still in progress.
		return true, makeDraft(true, "思考中…")
	default:
		return false, nil
	}
}

func sendEvent(ctx context.Context, out chan<- Event, ev Event) bool {
	select {
	case out <- ev:
		return true
	case <-ctx.Done():
		return false
	}
}
