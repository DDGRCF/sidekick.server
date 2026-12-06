package bridge

import (
	"crypto/sha256"
	"strings"
	"sync"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

// liveStreamState coordinates structured StreamingDraft state for one remote
// Chat subscription. It ONLY accepts structured signals from Frame_Input and
// per-agent native adapters (agentstream) — never raw PTY/tmux screen output.
type liveStreamState struct {
	mu            sync.Mutex
	wantDraft     bool
	tool          string
	model         string
	committedTail string
	lastDraft     draftSnapshot
}

type draftSnapshot struct {
	active   bool
	text     string
	thinking string
	status   string
}

func messageProtoDigest(m *sidekickv1.Message) [32]byte {
	raw, _ := proto.MarshalOptions{Deterministic: true}.Marshal(m)
	return sha256.Sum256(raw)
}

func dialogProtoDigest(d *sidekickv1.InteractiveDialog) [32]byte {
	raw, _ := proto.MarshalOptions{Deterministic: true}.Marshal(d)
	return sha256.Sum256(raw)
}

func extractMessagePlainText(m *sidekickv1.Message) string {
	if m == nil {
		return ""
	}
	var out []string
	for _, p := range m.GetParts() {
		if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.GetText()) != "" {
			out = append(out, strings.TrimSpace(tp.GetText()))
		}
	}
	return strings.Join(out, "\n\n")
}

func hasInteractiveQuestionToolCall(m *sidekickv1.Message) bool {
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

// isInteractiveSlashCommand reports whether text is a CLI UI slash command
// (such as /model, /thinking, /settings, /resume) that opens a secondary dialog
// or runs a local command rather than starting an assistant prose turn.
func isInteractiveSlashCommand(text string) bool {
	t := strings.TrimSpace(text)
	if !strings.HasPrefix(t, "/") {
		return false
	}
	cmd := strings.ToLower(strings.Fields(t)[0])
	switch cmd {
	case "/model", "/models", "/thinking", "/settings", "/config", "/theme",
		"/resume", "/session", "/sessions", "/tree", "/login", "/logout",
		"/permissions", "/approvals", "/mcp", "/skills", "/agents",
		"/help", "/clear", "/compact", "/btw", "/status", "/cost", "/fork", "/quit", "/exit":
		return true
	}
	return false
}

func (s *liveStreamState) activeModelLocked() string {
	if s.model != "" {
		return s.model
	}
	return s.tool
}

// beginPrompt marks a newly submitted user prompt as awaiting a structured
// agent response (emits a calm empty active draft; skips UI slash commands).
func (s *liveStreamState) beginPrompt(prompt, tool string) (emit bool, draft *sidekickv1.StreamingDraft) {
	if isInteractiveSlashCommand(prompt) {
		return false, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if tool != "" {
		s.tool = tool
	}
	s.committedTail = ""
	if !s.wantDraft {
		return false, nil
	}
	next := draftSnapshot{active: true, status: "思考中…"}
	if s.lastDraft == next {
		return false, nil
	}
	s.lastDraft = next
	return true, &sidekickv1.StreamingDraft{
		Active: true,
		Status: next.status,
		Model:  s.activeModelLocked(),
	}
}

// onAgentDraft applies a native structured StreamingDraft event emitted by an
// agentstream adapter (e.g. Pi's real-time thinking_delta + text_delta).
func (s *liveStreamState) onAgentDraft(d *sidekickv1.StreamingDraft) (emit bool, out *sidekickv1.StreamingDraft) {
	if d == nil {
		return false, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if !s.wantDraft {
		return false, nil
	}
	if d.GetModel() != "" {
		s.model = d.GetModel()
	}
	next := draftSnapshot{
		active:   d.GetActive(),
		text:     d.GetText(),
		thinking: d.GetThinking(),
		status:   d.GetStatus(),
	}
	if !next.active {
		next = draftSnapshot{}
	}
	// Suppress duplicate draft matching an already-committed assistant reply.
	if next.active && next.text != "" && s.committedTail != "" {
		if collapseSpace(s.committedTail) == collapseSpace(next.text) {
			return false, nil
		}
	}
	if next == s.lastDraft {
		return false, nil
	}
	s.lastDraft = next
	return true, &sidekickv1.StreamingDraft{
		Active:   next.active,
		Text:     next.text,
		Thinking: next.thinking,
		Status:   next.status,
		Model:    s.activeModelLocked(),
	}
}

func hasNonQuestionToolCall(m *sidekickv1.Message) bool {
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

// onCommittedMessage updates committed assistant state and clears any redundant draft.
func (s *liveStreamState) onCommittedMessage(m *sidekickv1.Message) (emit bool, out *sidekickv1.StreamingDraft) {
	if m == nil {
		return false, nil
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if m.GetModel() != "" {
		s.model = m.GetModel()
	}
	if m.GetRole() == sidekickv1.Role_ROLE_USER {
		s.committedTail = ""
		return false, nil
	}
	if m.GetRole() == sidekickv1.Role_ROLE_ASSISTANT {
		txt := extractMessagePlainText(m)
		hasTool := hasNonQuestionToolCall(m)
		hasQuestion := hasInteractiveQuestionToolCall(m)
		if txt != "" && !hasTool {
			s.committedTail = txt
		}
		// Only clear active streaming when the turn actually concludes (final text without
		// pending tool calls, or an interactive ask_user_question waiting on user input).
		if (hasQuestion || (txt != "" && !hasTool)) && (s.lastDraft.active || s.lastDraft.text != "" || s.lastDraft.thinking != "") {
			s.lastDraft = draftSnapshot{}
			if s.wantDraft {
				return true, &sidekickv1.StreamingDraft{
					Active: false,
					Model:  s.activeModelLocked(),
				}
			}
		}
	}
	return false, nil
}

func collapseSpace(s string) string {
	return strings.Join(strings.Fields(s), " ")
}
