package history

import (
	"bufio"
	"context"
	"encoding/json"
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
	IsMeta      bool   `json:"isMeta"`
	Message     *struct {
		Role       string          `json:"role"`
		Model      string          `json:"model"`
		StopReason string          `json:"stop_reason"`
		Content    json.RawMessage `json:"content"`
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
			if raw.Message == nil || raw.IsMeta || raw.IsSidechain {
				continue
			}
			role := sidekickv1.Role_ROLE_USER
			if raw.Type == "assistant" || raw.Message.Role == "assistant" {
				role = sidekickv1.Role_ROLE_ASSISTANT
			}
			parts := parseClaudeParts(raw.Message.Content)
			if role == sidekickv1.Role_ROLE_USER {
				// Claude Code stores tool_result blocks inside role="user" records.
				// Classify tool_result-only records as ROLE_TOOL so multi-step assistant
				// turns stay merged in Chat and every ToolCall pairs with its ToolResult.
				hasToolResult := false
				hasNonTool := false
				cleaned := make([]*sidekickv1.Part, 0, len(parts))
				for _, pt := range parts {
					if pt.GetToolResult() != nil {
						hasToolResult = true
						cleaned = append(cleaned, pt)
						continue
					}
					if tp := pt.GetText(); tp != nil {
						c := CleanUserPrompt(tp.Text)
						if c == "" {
							continue
						}
						tp.Text = c
					}
					hasNonTool = true
					cleaned = append(cleaned, pt)
				}
				parts = cleaned
				if hasToolResult && !hasNonTool {
					role = sidekickv1.Role_ROLE_TOOL
				}
			}
			if len(parts) == 0 {
				continue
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
	reconcileToolCallStatuses(res.msgs)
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

func parseClaudeSummary(meta jsonlFileMeta) (*sidekickv1.HistoryEntry, string, string, error) {
	cacheKey := "claude\x00" + meta.path
	if v, ok := historySummaryCache.Load(cacheKey); ok {
		c := v.(cachedHistorySummary)
		if c.size == meta.size && c.modNano == meta.modNano {
			return c.entry, c.id, c.cwd, nil
		}
	}
	var entry *sidekickv1.HistoryEntry
	var id, cwd string
	if meta.size <= fastSummaryFullParseLimit {
		parsed, err := parseClaudeFile(meta.path)
		if err != nil {
			return nil, "", "", err
		}
		id, cwd = parsed.id, parsed.cwd
		if parsed.id != "" && len(parsed.msgs) > 0 {
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        parsed.id,
					Provider:  "claude",
					Resumable: true,
				},
				Tool:          "claude",
				Cwd:           parsed.cwd,
				Title:         parsed.title,
				CreatedUnixMs: parsed.createdMs,
				UpdatedUnixMs: parsed.updatedMs,
				MessageCount:  uint32(len(parsed.msgs)),
				Preview:       lastPreview(parsed.msgs),
			}
		}
	} else {
		head, tail, err := readHeadAndTailLines(meta.path, meta.size, fastSummaryHeadBytes, fastSummaryTailBytes)
		if err != nil {
			return nil, "", "", err
		}
		var title string
		var createdMs, updatedMs int64
		var previewMsgs []*sidekickv1.Message
		process := func(lines []string) {
			for _, line := range lines {
				var raw claudeLine
				if json.Unmarshal([]byte(line), &raw) != nil {
					continue
				}
				if id == "" {
					if raw.SessionID != "" {
						id = raw.SessionID
					} else if raw.SessionID2 != "" {
						id = raw.SessionID2
					}
				}
				if cwd == "" && raw.Cwd != "" {
					cwd = raw.Cwd
				}
				if ts := ParseTimestamp(raw.Timestamp); ts > 0 {
					if createdMs == 0 {
						createdMs = ts
					}
					if ts > updatedMs {
						updatedMs = ts
					}
				}
				if raw.Type == "summary" && raw.Summary != "" {
					title = raw.Summary
				} else if (raw.Type == "user" || raw.Type == "assistant") && raw.Message != nil {
					role := sidekickv1.Role_ROLE_USER
					if raw.Type == "assistant" || raw.Message.Role == "assistant" {
						role = sidekickv1.Role_ROLE_ASSISTANT
					}
					parts := parseClaudeParts(raw.Message.Content)
					if role == sidekickv1.Role_ROLE_USER {
						cleaned := make([]*sidekickv1.Part, 0, len(parts))
						for _, pt := range parts {
							if tp := pt.GetText(); tp != nil {
								c := CleanUserPrompt(tp.Text)
								if c == "" {
									continue
								}
								tp.Text = c
							}
							cleaned = append(cleaned, pt)
						}
						parts = cleaned
					}
					if len(parts) > 0 {
						if title == "" && role == sidekickv1.Role_ROLE_USER {
							for _, pt := range parts {
								if tp := pt.GetText(); tp != nil && tp.Text != "" {
									title = Preview(tp.Text)
									break
								}
							}
						}
						previewMsgs = append(previewMsgs, &sidekickv1.Message{Role: role, Parts: parts})
					}
				}
			}
		}
		process(head)
		if len(tail) > 0 {
			previewMsgs = nil
			process(tail)
		}
		if id == "" {
			id = strings.TrimSuffix(meta.name, ".jsonl")
		}
		if updatedMs == 0 {
			updatedMs = meta.modNano / 1e6
		}
		if createdMs == 0 {
			createdMs = updatedMs
		}
		if id != "" {
			estCount := uint32(meta.size / 2048)
			if estCount == 0 {
				estCount = 1
			}
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        id,
					Provider:  "claude",
					Resumable: true,
				},
				Tool:          "claude",
				Cwd:           cwd,
				Title:         title,
				CreatedUnixMs: createdMs,
				UpdatedUnixMs: updatedMs,
				MessageCount:  estCount,
				Preview:       lastPreview(previewMsgs),
			}
		}
	}
	historySummaryCache.Store(cacheKey, cachedHistorySummary{
		size:    meta.size,
		modNano: meta.modNano,
		id:      id,
		cwd:     cwd,
		entry:   entry,
	})
	return entry, id, cwd, nil
}

func readClaudeHeaderCwd(path string) string {
	lines, err := readHeaderLines(path, 32*1024, 12)
	if err != nil {
		return ""
	}
	for _, line := range lines {
		var raw claudeLine
		if json.Unmarshal([]byte(line), &raw) == nil && raw.Cwd != "" {
			return raw.Cwd
		}
	}
	return ""
}

// List enumerates recent claude conversations under root using cached head/tail summaries.
func (p ClaudeParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	files, err := collectRecentJSONLFiles(ctx, root, fastListMaxScanFiles)
	if err != nil {
		return nil, err
	}
	entries := make([]*sidekickv1.HistoryEntry, 0, len(files))
	for _, f := range files {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		e, _, _, perr := parseClaudeSummary(f)
		if perr != nil || e == nil {
			continue
		}
		entries = append(entries, e)
	}
	sort.Slice(entries, func(i, j int) bool {
		return entries[i].UpdatedUnixMs > entries[j].UpdatedUnixMs
	})
	return entries, nil
}

// Find locates the claude JSONL file for convID under root.
func (p ClaudeParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	files, err := collectRecentJSONLFiles(ctx, root, 0)
	if err != nil {
		return Handle{}, err
	}
	for _, f := range files {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		if strings.TrimSuffix(f.name, ".jsonl") == convID {
			return Handle{
				Provider:       p.Provider(),
				ConversationID: convID,
				Path:           f.path,
				Cwd:            readClaudeHeaderCwd(f.path),
				Resumable:      true,
			}, nil
		}
	}
	return Handle{}, ErrNotFound
}

func loadClaudeMessagesCached(path string) ([]*sidekickv1.Message, error) {
	msgs, _, err := loadOrParseTranscript("claude", path, func() ([]*sidekickv1.Message, []string, error) {
		parsed, err := parseClaudeFile(path)
		if err != nil {
			return nil, nil, err
		}
		return parsed.msgs, nil, nil
	})
	return msgs, err
}

// Messages returns normalized messages after afterSeq.
func (ClaudeParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	all, err := loadClaudeMessagesCached(h.Path)
	if err != nil {
		return nil, false, err
	}
	msgs, more := paginateMessagesBefore(all, afterSeq, beforeSeq, limit)
	return msgs, more, nil
}

// Watch watches the claude JSONL file for updates.
func (ClaudeParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchJSONLFile(ctx, h.Path, func() ([]*sidekickv1.Message, error) {
		return loadClaudeMessagesCached(h.Path)
	})
}
