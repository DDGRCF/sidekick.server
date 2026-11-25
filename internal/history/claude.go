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

// ClaudeParser parses Claude Code JSONL transcripts under ~/.claude/projects.
type ClaudeParser struct{}

// Provider returns "claude".
func (ClaudeParser) Provider() string { return "claude" }

// Roots returns claude project roots.
func (ClaudeParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	return []string{expandHome("~/.claude/projects")}
}

type claudeLine struct {
	Type        string `json:"type"`
	UUID        string `json:"uuid"`
	ParentUUID  string `json:"parentUuid"`
	SessionID   string `json:"sessionId"`
	SessionID2  string `json:"session_id"`
	Cwd         string `json:"cwd"`
	Timestamp   string `json:"timestamp"`
	Summary     string `json:"summary"`
	IsSidechain bool   `json:"isSidechain"`
	Message     *struct {
		Role    string          `json:"role"`
		Model   string          `json:"model"`
		Content json.RawMessage `json:"content"`
	} `json:"message"`
}

type claudeParsed struct {
	id        string
	cwd       string
	title     string
	createdMs int64
	updatedMs int64
	msgs      []*sidekickv1.Message
}

func parseClaudeFile(path string) (claudeParsed, error) {
	f, err := os.Open(path)
	if err != nil {
		return claudeParsed{}, err
	}
	defer func() {
		_ = f.Close()
	}()

	var res claudeParsed
	var seq uint64
	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 8192), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var raw claudeLine
		if err := json.Unmarshal([]byte(line), &raw); err != nil {
			continue
		}
		if res.id == "" {
			if raw.SessionID != "" {
				res.id = raw.SessionID
			} else if raw.SessionID2 != "" {
				res.id = raw.SessionID2
			}
		}
		if res.cwd == "" && raw.Cwd != "" {
			res.cwd = raw.Cwd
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
		case "summary":
			if raw.Summary != "" {
				res.title = raw.Summary
			}
		case "user", "assistant":
			if raw.Message == nil {
				continue
			}
			parts := parseClaudeParts(raw.Message.Content)
			if len(parts) == 0 {
				continue
			}
			role := sidekickv1.Role_ROLE_USER
			if raw.Type == "assistant" || raw.Message.Role == "assistant" {
				role = sidekickv1.Role_ROLE_ASSISTANT
			}
			seq++
			res.msgs = append(res.msgs, &sidekickv1.Message{
				Seq:           seq,
				Id:            raw.UUID,
				Role:          role,
				Parts:         parts,
				CreatedUnixMs: ts,
				Model:         raw.Message.Model,
			})
		}
	}
	if err := scanner.Err(); err != nil {
		return claudeParsed{}, err
	}
	if res.id == "" {
		res.id = strings.TrimSuffix(filepath.Base(path), ".jsonl")
	}
	if res.title == "" {
		for _, m := range res.msgs {
			if m.Role == sidekickv1.Role_ROLE_USER {
				for _, p := range m.Parts {
					if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
						res.title = Preview(tp.Text)
						break
					}
				}
				if res.title != "" {
					break
				}
			}
		}
	}
	if info, err := os.Stat(path); err == nil && res.updatedMs == 0 {
		res.updatedMs = info.ModTime().UnixMilli()
	}
	return res, nil
}

func parseClaudeParts(raw json.RawMessage) []*sidekickv1.Part {
	if len(raw) == 0 {
		return nil
	}
	var str string
	if err := json.Unmarshal(raw, &str); err == nil {
		if str == "" {
			return nil
		}
		return []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: str}},
		}}
	}

	var blocks []struct {
		Type      string          `json:"type"`
		Text      string          `json:"text"`
		Thinking  string          `json:"thinking"`
		ID        string          `json:"id"`
		Name      string          `json:"name"`
		Input     any             `json:"input"`
		ToolUseID string          `json:"tool_use_id"`
		Content   json.RawMessage `json:"content"`
		IsError   bool            `json:"is_error"`
		Source    *struct {
			Type      string `json:"type"`
			MediaType string `json:"media_type"`
			Data      string `json:"data"`
		} `json:"source"`
	}
	if err := json.Unmarshal(raw, &blocks); err != nil {
		return nil
	}
	var parts []*sidekickv1.Part
	for _, b := range blocks {
		switch b.Type {
		case "text":
			if b.Text != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: b.Text}},
				})
			}
		case "image":
			if b.Source != nil && b.Source.Type == "base64" {
				if mp := buildDataMediaPart(b.Source.Data, b.Source.MediaType, ""); mp != nil {
					parts = append(parts, mp)
				}
			}
		case "thinking":
			txt := b.Thinking
			if txt == "" {
				txt = b.Text
			}
			if txt != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: txt}},
				})
			}
		case "tool_use":
			parts = append(parts, &sidekickv1.Part{
				Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
					CallId:    b.ID,
					Name:      b.Name,
					InputJson: jsonString(b.Input),
					Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
				}},
			})
		case "tool_result":
			outStr := flattenClaudeToolResult(b.Content)
			outStr, trunc := TruncateOutput(outStr)
			parts = append(parts, &sidekickv1.Part{
				Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId:    b.ToolUseID,
					Output:    outStr,
					IsError:   b.IsError,
					Truncated: trunc,
				}},
			})
		}
	}
	return parts
}

func flattenClaudeToolResult(raw json.RawMessage) string {
	if len(raw) == 0 {
		return ""
	}
	var s string
	if err := json.Unmarshal(raw, &s); err == nil {
		return s
	}
	var items []struct {
		Type string `json:"type"`
		Text string `json:"text"`
	}
	if err := json.Unmarshal(raw, &items); err == nil {
		var sb strings.Builder
		for _, it := range items {
			if it.Text != "" {
				if sb.Len() > 0 {
					sb.WriteByte('\n')
				}
				sb.WriteString(it.Text)
			}
		}
		return sb.String()
	}
	return string(raw)
}

// List enumerates all claude conversations under root.
func (p ClaudeParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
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
		parsed, perr := parseClaudeFile(path)
		if perr != nil || parsed.id == "" || len(parsed.msgs) == 0 {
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

// Find locates the claude JSONL file for convID under root.
func (p ClaudeParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	var found Handle
	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(d.Name(), ".jsonl") {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if strings.TrimSuffix(d.Name(), ".jsonl") == convID {
			parsed, perr := parseClaudeFile(path)
			if perr == nil {
				found = Handle{Provider: p.Provider(), ConversationID: convID, Path: path, Cwd: parsed.cwd, Resumable: true}
				return fs.SkipAll
			}
		}
		return nil
	})
	if found.Path == "" {
		return Handle{}, ErrNotFound
	}
	return found, nil
}

// Messages returns normalized messages after afterSeq.
func (ClaudeParser) Messages(_ context.Context, h Handle, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	parsed, err := parseClaudeFile(h.Path)
	if err != nil {
		return nil, false, err
	}
	msgs, more := paginateMessages(parsed.msgs, afterSeq, limit)
	return msgs, more, nil
}

// Watch watches the claude JSONL file for updates.
func (ClaudeParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchJSONLFile(ctx, h.Path, func() ([]*sidekickv1.Message, error) {
		parsed, err := parseClaudeFile(h.Path)
		if err != nil {
			return nil, err
		}
		return parsed.msgs, nil
	})
}
