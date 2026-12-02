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
	var lastFromEventMsg bool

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
		case "event_msg":
			// Older Codex CLI versions (<=0.146) emit `event_msg/agent_message` for running
			// commentary (sometimes without a matching `response_item`), while otherwise
			// duplicating an adjacent `response_item/message`. Newer versions (>=0.147) write
			// commentary directly to `response_item`; adjacent identical pairs are merged below.
			msg := parseCodexEventMsg(raw.Payload, ts, currentModel)
			if msg != nil {
				if len(res.msgs) > 0 && !lastFromEventMsg {
					if prevTxt := codexAssistantText(res.msgs[len(res.msgs)-1]); prevTxt != "" && prevTxt == codexAssistantText(msg) {
						continue
					}
				}
				seq++
				msg.Seq = seq
				res.msgs = append(res.msgs, msg)
				lastFromEventMsg = true
			}
		case "response_item":
			msg := parseCodexResponseItem(raw.Payload, ts, currentModel)
			if msg != nil {
				if lastFromEventMsg && len(res.msgs) > 0 {
					prev := res.msgs[len(res.msgs)-1]
					if prevTxt := codexAssistantText(prev); prevTxt != "" && prevTxt == codexAssistantText(msg) {
						// Merge in-place while preserving prev.Seq so watchJSONLFile never observes a length drop or seq shift.
						msg.Seq = prev.Seq
						if msg.CreatedUnixMs == 0 {
							msg.CreatedUnixMs = prev.CreatedUnixMs
						}
						if msg.Model == "" {
							msg.Model = prev.Model
						}
						res.msgs[len(res.msgs)-1] = msg
						lastFromEventMsg = false
						continue
					}
				}
				seq++
				msg.Seq = seq
				res.msgs = append(res.msgs, msg)
				lastFromEventMsg = false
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
	reconcileToolCallStatuses(res.msgs)
	return res, nil
}

func codexAssistantText(m *sidekickv1.Message) string {
	if m == nil || m.Role != sidekickv1.Role_ROLE_ASSISTANT || len(m.Parts) == 0 {
		return ""
	}
	var sb strings.Builder
	for _, p := range m.Parts {
		tp := p.GetText()
		if tp == nil {
			return ""
		}
		if t := strings.TrimSpace(tp.Text); t != "" {
			if sb.Len() > 0 {
				sb.WriteByte('\n')
			}
			sb.WriteString(t)
		}
	}
	return sb.String()
}

// parseCodexEventMsg extracts assistant text from legacy Codex `event_msg/agent_message` records.
// Adjacent duplicates with `response_item/message` are deduplicated in-place by parseCodexFile.
func parseCodexEventMsg(payload json.RawMessage, ts int64, model string) *sidekickv1.Message {
	var ev struct {
		Type    string `json:"type"`
		Message string `json:"message"`
	}
	if err := json.Unmarshal(payload, &ev); err != nil || ev.Type != "agent_message" {
		return nil
	}
	txt := strings.TrimSpace(ev.Message)
	if txt == "" {
		return nil
	}
	return &sidekickv1.Message{
		Role:          sidekickv1.Role_ROLE_ASSISTANT,
		Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}}},
		CreatedUnixMs: ts,
		Model:         model,
	}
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
		if role == sidekickv1.Role_ROLE_SYSTEM || role == sidekickv1.Role_ROLE_UNSPECIFIED {
			return nil
		}
		var parts []*sidekickv1.Part
		var blocks []struct {
			Type     string `json:"type"`
			Text     string `json:"text"`
			ImageURL string `json:"image_url"`
		}
		if err := json.Unmarshal(base.Content, &blocks); err == nil {
			for _, b := range blocks {
				if b.Text != "" {
					txt := b.Text
					if role == sidekickv1.Role_ROLE_USER {
						txt = CleanUserPrompt(txt)
						if txt == "" {
							continue
						}
					}
					parts = append(parts, &sidekickv1.Part{
						Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}},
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
				txt := str
				if role == sidekickv1.Role_ROLE_USER {
					txt = CleanUserPrompt(txt)
				}
				if txt != "" {
					parts = append(parts, &sidekickv1.Part{
						Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}},
					})
				}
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

func parseCodexSummary(meta jsonlFileMeta) (*sidekickv1.HistoryEntry, string, string, error) {
	cacheKey := "codex\x00" + meta.path
	if v, ok := historySummaryCache.Load(cacheKey); ok {
		c := v.(cachedHistorySummary)
		if c.size == meta.size && c.modNano == meta.modNano {
			return c.entry, c.id, c.cwd, nil
		}
	}

	var entry *sidekickv1.HistoryEntry
	var id, cwd string
	if meta.size <= fastSummaryFullParseLimit {
		parsed, err := parseCodexFile(meta.path)
		if err != nil {
			return nil, "", "", err
		}
		id, cwd = parsed.id, parsed.cwd
		if parsed.id != "" {
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        parsed.id,
					Provider:  "codex",
					Resumable: true,
				},
				Tool:          "codex",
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
		var createdMs, updatedMs int64
		var title string
		var previewMsgs []*sidekickv1.Message
		process := func(lines []string, captureTitle bool) {
			for _, line := range lines {
				var raw codexLine
				if json.Unmarshal([]byte(line), &raw) != nil {
					continue
				}
				ts := ParseTimestamp(raw.Timestamp)
				if ts > 0 {
					if createdMs == 0 {
						createdMs = ts
					}
					if ts > updatedMs {
						updatedMs = ts
					}
				}
				switch raw.Type {
				case "session_meta":
					var m struct {
						ID        string `json:"id"`
						SessionID string `json:"session_id"`
						Cwd       string `json:"cwd"`
						Timestamp string `json:"timestamp"`
					}
					if json.Unmarshal(raw.Payload, &m) == nil {
						if m.ID != "" {
							id = m.ID
						} else if m.SessionID != "" {
							id = m.SessionID
						}
						if m.Cwd != "" {
							cwd = m.Cwd
						}
						if mts := ParseTimestamp(m.Timestamp); mts > 0 {
							createdMs = mts
						}
					}
				case "response_item":
					msg := parseCodexResponseItem(raw.Payload, ts, "")
					if msg != nil {
						if captureTitle && title == "" && msg.Role == sidekickv1.Role_ROLE_USER {
							for _, part := range msg.Parts {
								if tp := part.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
									title = Preview(tp.Text)
									break
								}
							}
						}
						previewMsgs = append(previewMsgs, msg)
					}
				}
			}
		}
		process(head, true)
		if len(tail) > 0 {
			previewMsgs = nil
			process(tail, false)
		}
		if updatedMs == 0 {
			updatedMs = meta.modNano / 1e6
		}
		if createdMs == 0 {
			createdMs = updatedMs
		}
		if id != "" {
			estCount := uint32(meta.size / 2048)
			if estCount < uint32(len(previewMsgs)) {
				estCount = uint32(len(previewMsgs))
			}
			if estCount == 0 {
				estCount = 1
			}
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        id,
					Provider:  "codex",
					Resumable: true,
				},
				Tool:          "codex",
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

func readCodexHeaderMeta(path string) (id, cwd string) {
	lines, err := readHeaderLines(path, 32*1024, 10)
	if err != nil {
		return "", ""
	}
	for _, line := range lines {
		var raw codexLine
		if json.Unmarshal([]byte(line), &raw) != nil || raw.Type != "session_meta" {
			continue
		}
		var m struct {
			ID        string `json:"id"`
			SessionID string `json:"session_id"`
			Cwd       string `json:"cwd"`
		}
		if json.Unmarshal(raw.Payload, &m) == nil {
			if m.ID != "" {
				id = m.ID
			} else if m.SessionID != "" {
				id = m.SessionID
			}
			cwd = m.Cwd
			if id != "" {
				return id, cwd
			}
		}
	}
	return id, cwd
}

// List enumerates recent codex conversations under root using cached head/tail summaries.
func (p CodexParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	files, err := collectRecentJSONLFiles(ctx, root, fastListMaxScanFiles)
	if err != nil {
		return nil, err
	}
	entries := make([]*sidekickv1.HistoryEntry, 0, len(files))
	for _, f := range files {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		e, _, _, perr := parseCodexSummary(f)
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

// Find locates the transcript file for convID under root using fast filename + header checks.
func (p CodexParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	files, err := collectRecentJSONLFiles(ctx, root, 0)
	if err != nil {
		return Handle{}, err
	}
	// Pass 1: fast path matching filename substring.
	for _, f := range files {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		if !strings.Contains(f.name, convID) {
			continue
		}
		if id, cwd := readCodexHeaderMeta(f.path); id == convID {
			return Handle{Provider: p.Provider(), ConversationID: convID, Path: f.path, Cwd: cwd, Resumable: true}, nil
		}
	}
	// Pass 2: check cached / header-only metadata without parsing full transcripts.
	for _, f := range files {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		cacheKey := "codex\x00" + f.path
		if v, ok := historySummaryCache.Load(cacheKey); ok {
			c := v.(cachedHistorySummary)
			if c.id == convID {
				return Handle{Provider: p.Provider(), ConversationID: convID, Path: f.path, Cwd: c.cwd, Resumable: true}, nil
			}
			if c.size == f.size && c.modNano == f.modNano && c.id != "" {
				continue
			}
		}
		if id, cwd := readCodexHeaderMeta(f.path); id == convID {
			return Handle{Provider: p.Provider(), ConversationID: convID, Path: f.path, Cwd: cwd, Resumable: true}, nil
		}
	}
	return Handle{}, ErrNotFound
}

func loadCodexMessagesCached(path string) ([]*sidekickv1.Message, error) {
	msgs, _, err := loadOrParseTranscript("codex", path, func() ([]*sidekickv1.Message, []string, error) {
		parsed, err := parseCodexFile(path)
		if err != nil {
			return nil, nil, err
		}
		return parsed.msgs, nil, nil
	})
	return msgs, err
}

// Messages returns normalized messages on the main chain after afterSeq.
func (CodexParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	all, err := loadCodexMessagesCached(h.Path)
	if err != nil {
		return nil, false, err
	}
	msgs, more := paginateMessagesBefore(all, afterSeq, beforeSeq, limit)
	return msgs, more, nil
}

// Watch watches the codex JSONL file for appended or truncated messages.
func (CodexParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchJSONLFile(ctx, h.Path, func() ([]*sidekickv1.Message, error) {
		return loadCodexMessagesCached(h.Path)
	})
}
