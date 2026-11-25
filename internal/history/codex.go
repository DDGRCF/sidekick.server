package history

import (
	"bufio"
	"context"
	"encoding/json"
	"io/fs"
	"os"
	"path/filepath"
	"sort"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// CodexParser parses OpenAI Codex CLI rollout JSONL transcripts.
type CodexParser struct{}

// Provider returns "codex".
func (CodexParser) Provider() string { return "codex" }

// Roots returns codex session roots ($CODEX_HOME/sessions or ~/.codex/sessions).
func (CodexParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	if home := envOr(cfg, "CODEX_HOME"); home != "" {
		return []string{filepath.Join(expandHome(home), "sessions")}
	}
	return []string{expandHome("~/.codex/sessions")}
}

type codexLine struct {
	Timestamp string          `json:"timestamp"`
	Type      string          `json:"type"`
	Payload   json.RawMessage `json:"payload"`
}

type codexParsed struct {
	id        string
	cwd       string
	createdMs int64
	updatedMs int64
	title     string
	msgs      []*sidekickv1.Message
}

func parseCodexFile(path string) (codexParsed, error) {
	f, err := os.Open(path)
	if err != nil {
		return codexParsed{}, err
	}
	defer func() {
		_ = f.Close()
	}()

	var res codexParsed
	var currentModel string
	var seq uint64

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 8192), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var raw codexLine
		if err := json.Unmarshal([]byte(line), &raw); err != nil {
			continue
		}
		ts := ParseTimestamp(raw.Timestamp)
		if ts > 0 {
			if res.createdMs == 0 {
				res.createdMs = ts
			}
			if ts > res.updatedMs {
				res.updatedMs = ts
			}
		}

		switch raw.Type {
		case "session_meta":
			var meta struct {
				ID        string `json:"id"`
				SessionID string `json:"session_id"`
				Cwd       string `json:"cwd"`
				Timestamp string `json:"timestamp"`
			}
			if err := json.Unmarshal(raw.Payload, &meta); err == nil {
				if meta.ID != "" {
					res.id = meta.ID
				} else if meta.SessionID != "" {
					res.id = meta.SessionID
				}
				if meta.Cwd != "" {
					res.cwd = meta.Cwd
				}
				if mts := ParseTimestamp(meta.Timestamp); mts > 0 {
					res.createdMs = mts
				}
			}
		case "turn_context":
			var tc struct {
				Model string `json:"model"`
			}
			if err := json.Unmarshal(raw.Payload, &tc); err == nil && tc.Model != "" {
				currentModel = tc.Model
			}
		case "response_item":
			msg := parseCodexResponseItem(raw.Payload, ts, currentModel)
			if msg != nil {
				seq++
				msg.Seq = seq
				res.msgs = append(res.msgs, msg)
				if res.title == "" && msg.Role == sidekickv1.Role_ROLE_USER {
					for _, p := range msg.Parts {
						if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
							res.title = Preview(tp.Text)
							break
						}
					}
				}
			}
		}
	}
	if err := scanner.Err(); err != nil {
		return codexParsed{}, err
	}
	if info, err := os.Stat(path); err == nil && res.updatedMs == 0 {
		res.updatedMs = info.ModTime().UnixMilli()
	}
	return res, nil
}

func parseCodexResponseItem(payload json.RawMessage, ts int64, model string) *sidekickv1.Message {
	var base struct {
		Type    string          `json:"type"`
		ID      string          `json:"id"`
		Role    string          `json:"role"`
		Content json.RawMessage `json:"content"`
		Summary []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"summary"`
		CallID    string `json:"call_id"`
		Name      string `json:"name"`
		Input     any    `json:"input"`
		Arguments any    `json:"arguments"`
		Output    any    `json:"output"`
		Status    string `json:"status"`
	}
	if err := json.Unmarshal(payload, &base); err != nil {
		return nil
	}

	switch base.Type {
	case "message":
		role := mapCodexRole(base.Role)
		var parts []*sidekickv1.Part
		var blocks []struct {
			Type     string `json:"type"`
			Text     string `json:"text"`
			ImageURL string `json:"image_url"`
		}
		if err := json.Unmarshal(base.Content, &blocks); err == nil {
			for _, b := range blocks {
				if b.Text != "" {
					parts = append(parts, &sidekickv1.Part{
						Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: b.Text}},
					})
				}
				if b.ImageURL != "" {
					if mp := buildDataMediaPart(b.ImageURL, "", ""); mp != nil {
						parts = append(parts, mp)
					}
				}
			}
		} else {
			var str string
			if err := json.Unmarshal(base.Content, &str); err == nil && str != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: str}},
				})
			}
		}
		if len(parts) == 0 {
			return nil
		}
		return &sidekickv1.Message{
			Id:            base.ID,
			Role:          role,
			Parts:         parts,
			CreatedUnixMs: ts,
			Model:         model,
		}
	case "reasoning":
		var parts []*sidekickv1.Part
		for _, s := range base.Summary {
			if s.Text != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: s.Text}},
				})
			}
		}
		if len(parts) == 0 {
			return nil
		}
		return &sidekickv1.Message{
			Id:            base.ID,
			Role:          sidekickv1.Role_ROLE_ASSISTANT,
			Parts:         parts,
			CreatedUnixMs: ts,
			Model:         model,
		}
	case "custom_tool_call", "function_call":
		inputJSON := jsonString(base.Input)
		if inputJSON == "" {
			inputJSON = jsonString(base.Arguments)
		}
		return &sidekickv1.Message{
			Id:   base.ID,
			Role: sidekickv1.Role_ROLE_ASSISTANT,
			Parts: []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
					CallId:    base.CallID,
					Name:      base.Name,
					InputJson: inputJSON,
					Status:    mapCodexToolStatus(base.Status),
				}},
			}},
			CreatedUnixMs: ts,
			Model:         model,
		}
	case "custom_tool_call_output", "function_call_output":
		out, truncated := TruncateOutput(jsonString(base.Output))
		return &sidekickv1.Message{
			Id:   base.ID,
			Role: sidekickv1.Role_ROLE_TOOL,
			Parts: []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId:    base.CallID,
					Output:    out,
					Truncated: truncated,
				}},
			}},
			CreatedUnixMs: ts,
			Model:         model,
		}
	default:
		return nil
	}
}

func mapCodexRole(role string) sidekickv1.Role {
	switch strings.ToLower(role) {
	case "user":
		return sidekickv1.Role_ROLE_USER
	case "assistant":
		return sidekickv1.Role_ROLE_ASSISTANT
	case "system", "developer":
		return sidekickv1.Role_ROLE_SYSTEM
	case "tool":
		return sidekickv1.Role_ROLE_TOOL
	default:
		return sidekickv1.Role_ROLE_UNSPECIFIED
	}
}

func mapCodexToolStatus(status string) sidekickv1.ToolCallStatus {
	switch strings.ToLower(status) {
	case "pending":
		return sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING
	case "running", "in_progress":
		return sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
	case "failed", "error":
		return sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
	default:
		return sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
	}
}

// List enumerates all codex conversations under root.
func (p CodexParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	if _, err := os.Stat(root); os.IsNotExist(err) {
		return nil, nil
	}
	var entries []*sidekickv1.HistoryEntry
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if d.IsDir() || !strings.HasSuffix(d.Name(), ".jsonl") {
			return nil
		}
		parsed, perr := parseCodexFile(path)
		if perr != nil || parsed.id == "" {
			return nil
		}
		entries = append(entries, &sidekickv1.HistoryEntry{
			Conversation: &sidekickv1.Conversation{
				Id:        parsed.id,
				Provider:  p.Provider(),
				Resumable: true,
			},
			Tool:          p.Provider(),
			Cwd:           parsed.cwd,
			Title:         parsed.title,
			CreatedUnixMs: parsed.createdMs,
			UpdatedUnixMs: parsed.updatedMs,
			MessageCount:  uint32(len(parsed.msgs)),
			Preview:       lastPreview(parsed.msgs),
		})
		return nil
	})
	if err != nil {
		return nil, err
	}
	sort.Slice(entries, func(i, j int) bool {
		return entries[i].UpdatedUnixMs > entries[j].UpdatedUnixMs
	})
	return entries, nil
}

// Find locates the transcript file for convID under root.
func (p CodexParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	var found Handle
	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(d.Name(), ".jsonl") {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if !strings.Contains(d.Name(), convID) {
			// Check first line too in case filename differs.
			parsed, perr := parseCodexFile(path)
			if perr == nil && parsed.id == convID {
				found = Handle{Provider: p.Provider(), ConversationID: convID, Path: path, Cwd: parsed.cwd, Resumable: true}
				return fs.SkipAll
			}
			return nil
		}
		parsed, perr := parseCodexFile(path)
		if perr == nil && parsed.id == convID {
			found = Handle{Provider: p.Provider(), ConversationID: convID, Path: path, Cwd: parsed.cwd, Resumable: true}
			return fs.SkipAll
		}
		return nil
	})
	if found.Path == "" {
		return Handle{}, ErrNotFound
	}
	return found, nil
}

// Messages returns normalized messages on the main chain after afterSeq.
func (CodexParser) Messages(_ context.Context, h Handle, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	parsed, err := parseCodexFile(h.Path)
	if err != nil {
		return nil, false, err
	}
	msgs, more := paginateMessages(parsed.msgs, afterSeq, limit)
	return msgs, more, nil
}

// Watch watches the codex JSONL file for appended or truncated messages.
func (CodexParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchJSONLFile(ctx, h.Path, func() ([]*sidekickv1.Message, error) {
		parsed, err := parseCodexFile(h.Path)
		if err != nil {
			return nil, err
		}
		return parsed.msgs, nil
	})
}
