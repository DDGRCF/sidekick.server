// Package agentstream translates each supported AI coding agent's native
// structured protocol/transcript events (Pi, Codex, Claude, Antigravity/agy, Devin)
// into normalized Chat Message and StreamingDraft events — strictly isolated from
// raw PTY/tmux terminal screen output.
package agentstream

import (
	"context"
	"fmt"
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

func messageHasRunningTool(m *sidekickv1.Message) bool {
	if m == nil {
		return false
	}
	for _, p := range m.GetParts() {
		if tc := p.GetToolCall(); tc != nil {
			if tc.GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING ||
				tc.GetStatus() == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING {
				return true
			}
		}
	}
	return false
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

// inferDraftFromMessage derives a clean structured active/idle state solely from
// committed native conversation messages (never from terminal screen output).
func inferDraftFromMessage(m *sidekickv1.Message, defaultModel string) (emit bool, active bool, model string) {
	if m == nil {
		return false, false, defaultModel
	}
	model = m.GetModel()
	if model == "" {
		model = defaultModel
	}
	switch m.GetRole() {
	case sidekickv1.Role_ROLE_USER, sidekickv1.Role_ROLE_TOOL:
		return true, true, model
	case sidekickv1.Role_ROLE_ASSISTANT:
		if messageHasInteractiveQuestion(m) {
			return true, false, model
		}
		if messageHasRunningTool(m) || messageHasNonQuestionToolCall(m) {
			// Assistant invoked a tool (even with brief narration text before it):
			// keep the turn active so consecutive steps stay unified.
			return true, true, model
		}
		if messageHasText(m) {
			return true, false, model
		}
		// Thinking-only assistant message means turn is still in progress.
		return true, true, model
	default:
		return false, false, model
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
