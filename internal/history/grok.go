package history

import (
	"bufio"
	"context"
	"encoding/json"
	"net/url"
	"os"
	"path/filepath"
	"sort"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/fsnotify/fsnotify"
)

// GrokParser parses Grok Build sessions under ~/.grok/sessions/<urlencoded-cwd>/<session_id>/.
type GrokParser struct{}

// Provider returns "grok".
func (GrokParser) Provider() string { return "grok" }

// Roots returns grok session directories (respecting GROK_HOME).
func (GrokParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	home := expandHome("~/.grok")
	if h := envOr(cfg, "GROK_HOME"); h != "" {
		home = expandHome(h)
	}
	return []string{filepath.Join(home, "sessions")}
}

type grokSummaryDoc struct {
	Info *struct {
		ID  string `json:"id"`
		Cwd string `json:"cwd"`
	} `json:"info"`
	SessionSummary string `json:"session_summary"`
	GeneratedTitle string `json:"generated_title"`
	CreatedAt      string `json:"created_at"`
	UpdatedAt      string `json:"updated_at"`
	LastActiveAt   string `json:"last_active_at"`
	NumChatMsgs    uint32 `json:"num_chat_messages"`
}

func isSafeGrokSessionID(id string) bool {
	return id != "" && id != "." && id != ".." && !strings.ContainsAny(id, "/\\ \t\r\n")
}

func decodeGrokCwdDir(name string) string {
	u, err := url.PathUnescape(name)
	if err == nil && filepath.IsAbs(u) {
		return u
	}
	return ""
}

func parseGrokSummary(sessDir, fallbackID, fallbackCwd string) (*sidekickv1.HistoryEntry, string, string) {
	chatPath := filepath.Join(sessDir, "chat_history.jsonl")
	chatInfo, chatErr := os.Stat(chatPath)
	if chatErr != nil || chatInfo.IsDir() || chatInfo.Size() == 0 {
		return nil, "", ""
	}
	sumPath := filepath.Join(sessDir, "summary.json")
	sumInfo, sumErr := os.Stat(sumPath)
	cacheSize := chatInfo.Size()
	cacheMod := chatInfo.ModTime().UnixNano()
	if sumErr == nil {
		cacheSize += sumInfo.Size()
		if m := sumInfo.ModTime().UnixNano(); m > cacheMod {
			cacheMod = m
		}
	}

	cacheKey := "grok\x00" + chatPath
	if v, ok := historySummaryCache.Load(cacheKey); ok {
		c := v.(cachedHistorySummary)
		if c.size == cacheSize && c.modNano == cacheMod {
			return c.entry, c.id, c.cwd
		}
	}

	id := fallbackID
	cwd := fallbackCwd
	var title, preview string
	var createdMs, updatedMs int64
	var msgCount uint32

	if raw, err := os.ReadFile(sumPath); err == nil {
		var doc grokSummaryDoc
		if json.Unmarshal(raw, &doc) == nil {
			if doc.Info != nil {
				if doc.Info.ID != "" {
					id = doc.Info.ID
				}
				if doc.Info.Cwd != "" {
					cwd = doc.Info.Cwd
				}
			}
			title = Preview(doc.GeneratedTitle)
			if title == "" {
				title = Preview(doc.SessionSummary)
			}
			preview = Preview(doc.SessionSummary)
			createdMs = ParseTimestamp(doc.CreatedAt)
			updatedMs = ParseTimestamp(doc.LastActiveAt)
			if u := ParseTimestamp(doc.UpdatedAt); u > updatedMs {
				updatedMs = u
			}
			msgCount = doc.NumChatMsgs
		}
	}

	if updatedMs == 0 {
		updatedMs = chatInfo.ModTime().UnixMilli()
	}
	if createdMs == 0 {
		createdMs = updatedMs
	}

	if title == "" || preview == "" || msgCount == 0 {
		if msgs, _, perr := parseGrokChatHistory(chatPath, createdMs); perr == nil && len(msgs) > 0 {
			if msgCount == 0 {
				msgCount = uint32(len(msgs))
			}
			if title == "" {
				for _, m := range msgs {
					if m.Role == sidekickv1.Role_ROLE_USER {
						for _, pt := range m.Parts {
							if tp := pt.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
								title = Preview(tp.Text)
								break
							}
						}
						if title != "" {
							break
						}
					}
				}
			}
			if preview == "" {
				preview = lastPreview(msgs)
			}
		}
	}

	if id == "" {
		return nil, "", ""
	}
	if title == "" {
		title = "Grok session"
	}
	entry := &sidekickv1.HistoryEntry{
		Conversation: &sidekickv1.Conversation{
			Id:        id,
			Provider:  "grok",
			Resumable: true,
		},
		Tool:          "grok",
		Cwd:           cwd,
		Title:         title,
		CreatedUnixMs: createdMs,
		UpdatedUnixMs: updatedMs,
		MessageCount:  msgCount,
		Preview:       preview,
	}
	historySummaryCache.Store(cacheKey, cachedHistorySummary{
		size:    cacheSize,
		modNano: cacheMod,
		id:      id,
		cwd:     cwd,
		entry:   entry,
	})
	return entry, id, cwd
}

// List enumerates recent grok conversations under root.
func (GrokParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	cwdDirs, err := os.ReadDir(root)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}

	type candidate struct {
		dir string
		id  string
		cwd string
	}
	var cands []candidate
	for _, cd := range cwdDirs {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if !cd.IsDir() {
			continue
		}
		cwdPath := filepath.Join(root, cd.Name())
		fallbackCwd := decodeGrokCwdDir(cd.Name())
		sessDirs, rerr := os.ReadDir(cwdPath)
		if rerr != nil {
			continue
		}
		for _, sd := range sessDirs {
			if !sd.IsDir() || !isSafeGrokSessionID(sd.Name()) {
				continue
			}
			cands = append(cands, candidate{
				dir: filepath.Join(cwdPath, sd.Name()),
				id:  sd.Name(),
				cwd: fallbackCwd,
			})
		}
	}

	entries := make([]*sidekickv1.HistoryEntry, 0, len(cands))
	for _, c := range cands {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		e, _, _ := parseGrokSummary(c.dir, c.id, c.cwd)
		if e != nil {
			entries = append(entries, e)
		}
	}
	sort.Slice(entries, func(i, j int) bool {
		return entries[i].UpdatedUnixMs > entries[j].UpdatedUnixMs
	})
	return entries, nil
}

// Find locates the grok session transcript for convID under root.
func (GrokParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	if !isSafeGrokSessionID(convID) {
		return Handle{}, ErrNotFound
	}
	cwdDirs, err := os.ReadDir(root)
	if err != nil {
		if os.IsNotExist(err) {
			return Handle{}, ErrNotFound
		}
		return Handle{}, err
	}
	for _, cd := range cwdDirs {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		if !cd.IsDir() {
			continue
		}
		sessDir := filepath.Join(root, cd.Name(), convID)
		info, serr := os.Stat(sessDir)
		if serr != nil || !info.IsDir() {
			continue
		}
		chatPath := filepath.Join(sessDir, "chat_history.jsonl")
		sumPath := filepath.Join(sessDir, "summary.json")
		_, chatErr := os.Stat(chatPath)
		_, sumErr := os.Stat(sumPath)
		if chatErr != nil && sumErr != nil {
			continue
		}
		cwd := decodeGrokCwdDir(cd.Name())
		if raw, rerr := os.ReadFile(sumPath); rerr == nil {
			var doc grokSummaryDoc
			if json.Unmarshal(raw, &doc) == nil && doc.Info != nil && doc.Info.Cwd != "" {
				cwd = doc.Info.Cwd
			}
		}
		return Handle{
			Provider:       "grok",
			ConversationID: convID,
			Path:           chatPath,
			Cwd:            cwd,
			Resumable:      true,
		}, nil
	}
	return Handle{}, ErrNotFound
}

type grokChatRow struct {
	Type            string          `json:"type"`
	SyntheticReason string          `json:"synthetic_reason"`
	Content         json.RawMessage `json:"content"`
	ModelID         string          `json:"model_id"`
	ToolCallID      string          `json:"tool_call_id"`
	IsError         bool            `json:"is_error"`
	Timestamp       any             `json:"timestamp"`
	CreatedAt       any             `json:"created_at"`
	ToolCalls       []struct {
		ID        string `json:"id"`
		Name      string `json:"name"`
		Arguments any    `json:"arguments"`
	} `json:"tool_calls"`
	Summary []struct {
		Text string `json:"text"`
	} `json:"summary"`
}

func flattenGrokContent(raw json.RawMessage) string {
	if len(raw) == 0 || string(raw) == "null" {
		return ""
	}
	var str string
	if json.Unmarshal(raw, &str) == nil {
		return str
	}
	var items []struct {
		Type string `json:"type"`
		Text string `json:"text"`
	}
	if json.Unmarshal(raw, &items) == nil {
		var parts []string
		for _, it := range items {
			if it.Text != "" {
				parts = append(parts, it.Text)
			}
		}
		return strings.Join(parts, "\n")
	}
	var obj struct {
		Text string `json:"text"`
	}
	if json.Unmarshal(raw, &obj) == nil && obj.Text != "" {
		return obj.Text
	}
	return strings.TrimSpace(string(raw))
}

func extractGrokUserPrompt(raw string) (string, bool) {
	if sIdx := strings.Index(raw, "<user_query>"); sIdx >= 0 {
		rest := raw[sIdx+len("<user_query>"):]
		if eIdx := strings.Index(rest, "</user_query>"); eIdx >= 0 {
			rest = rest[:eIdx]
		}
		cleaned := CleanUserPrompt(rest)
		return cleaned, cleaned != ""
	}
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" || strings.HasPrefix(trimmed, "<user_info>") || strings.HasPrefix(trimmed, "<system-reminder>") {
		return "", false
	}
	cleaned := CleanUserPrompt(raw)
	return cleaned, cleaned != ""
}

func parseGrokChatHistory(path string, defaultTsMs int64) ([]*sidekickv1.Message, []string, error) {
	f, err := os.Open(path)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil, nil
		}
		return nil, nil, err
	}
	defer func() {
		_ = f.Close()
	}()
	if defaultTsMs == 0 {
		if info, serr := f.Stat(); serr == nil {
			defaultTsMs = info.ModTime().UnixMilli()
		}
	}

	var msgs []*sidekickv1.Message
	var pendingThinking []string
	var seq uint64
	lastModel := ""

	flushOrphanThinking := func(ts int64, model string) {
		if len(pendingThinking) == 0 {
			return
		}
		joined := strings.TrimSpace(strings.Join(pendingThinking, "\n"))
		pendingThinking = nil
		if joined == "" {
			return
		}
		seq++
		msgs = append(msgs, &sidekickv1.Message{
			Seq:           seq,
			Role:          sidekickv1.Role_ROLE_ASSISTANT,
			Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: joined}}}},
			CreatedUnixMs: ts,
			Model:         model,
		})
	}

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 8192), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var row grokChatRow
		if json.Unmarshal([]byte(line), &row) != nil {
			continue
		}
		ts := ParseTimestamp(row.Timestamp)
		if ts == 0 {
			ts = ParseTimestamp(row.CreatedAt)
		}
		if ts == 0 {
			ts = defaultTsMs
		}

		switch row.Type {
		case "system":
			continue
		case "reasoning":
			var blocks []string
			for _, sm := range row.Summary {
				if t := strings.TrimSpace(sm.Text); t != "" {
					blocks = append(blocks, t)
				}
			}
			if len(blocks) > 0 {
				pendingThinking = append(pendingThinking, strings.Join(blocks, "\n"))
			}
		case "user":
			if strings.TrimSpace(row.SyntheticReason) != "" {
				continue
			}
			txt, ok := extractGrokUserPrompt(flattenGrokContent(row.Content))
			if !ok {
				continue
			}
			flushOrphanThinking(ts, lastModel)
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:           seq,
				Role:          sidekickv1.Role_ROLE_USER,
				Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}}},
				CreatedUnixMs: ts,
			})
		case "assistant":
			if row.ModelID != "" {
				lastModel = row.ModelID
			}
			var parts []*sidekickv1.Part
			if len(pendingThinking) > 0 {
				joined := strings.TrimSpace(strings.Join(pendingThinking, "\n"))
				pendingThinking = nil
				if joined != "" {
					parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: joined}}})
				}
			}
			if txt := strings.TrimSpace(flattenGrokContent(row.Content)); txt != "" {
				parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}})
			}
			for _, tc := range row.ToolCalls {
				if tc.ID == "" && tc.Name == "" {
					continue
				}
				in := strings.TrimSpace(jsonString(tc.Arguments))
				if in == "" {
					in = "{}"
				}
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
						CallId:    tc.ID,
						Name:      tc.Name,
						InputJson: in,
						Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
					}},
				})
			}
			if len(parts) == 0 {
				continue
			}
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:           seq,
				Role:          sidekickv1.Role_ROLE_ASSISTANT,
				Parts:         parts,
				CreatedUnixMs: ts,
				Model:         row.ModelID,
			})
		case "tool_result":
			flushOrphanThinking(ts, lastModel)
			rawOut := flattenGrokContent(row.Content)
			if row.ToolCallID == "" && strings.TrimSpace(rawOut) == "" {
				continue
			}
			out, trunc := TruncateOutput(rawOut)
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:  seq,
				Role: sidekickv1.Role_ROLE_TOOL,
				Parts: []*sidekickv1.Part{{
					Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
						CallId:    row.ToolCallID,
						Output:    out,
						IsError:   row.IsError,
						Truncated: trunc,
					}},
				}},
				CreatedUnixMs: ts,
			})
		}
	}
	if err := scanner.Err(); err != nil {
		return nil, nil, err
	}
	flushOrphanThinking(defaultTsMs, lastModel)
	reconcileToolCallStatuses(msgs)
	return msgs, nil, nil
}

func loadGrokMessagesCached(path string) ([]*sidekickv1.Message, error) {
	msgs, _, err := loadOrParseTranscript("grok", path, func() ([]*sidekickv1.Message, []string, error) {
		return parseGrokChatHistory(path, 0)
	})
	return msgs, err
}

// Messages returns normalized messages for a grok conversation.
func (GrokParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, err := loadGrokMessagesCached(h.Path)
	if err != nil {
		return nil, false, err
	}
	paged, more := paginateMessagesBefore(msgs, afterSeq, beforeSeq, limit)
	return paged, more, nil
}

// Watch watches grok's chat_history.jsonl for live updates.
func (GrokParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	ch := make(chan Event, 32)
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return nil, err
	}
	_ = watcher.Add(filepath.Dir(h.Path))
	_ = watcher.Add(h.Path)

	prevSig := statSig(h.Path)
	initMsgs, err := loadGrokMessagesCached(h.Path)
	if err != nil {
		_ = watcher.Close()
		return nil, err
	}
	sentDigests := make(map[uint64][32]byte, len(initMsgs))
	for _, m := range initMsgs {
		sentDigests[m.Seq] = messageDigest(m)
	}

	go func() {
		defer close(ch)
		defer func() {
			_ = watcher.Close()
		}()
		ticker := fsnotifyTicker(80)
		defer ticker.Stop()

		check := func() {
			cur := statSig(h.Path)
			if !cur.exist {
				return
			}
			truncated := prevSig.exist && (cur.size < prevSig.size || (prevSig.ino != 0 && cur.ino != 0 && cur.ino != prevSig.ino))
			if !truncated && prevSig.exist && cur.size == prevSig.size {
				return
			}
			prevSig = cur

			msgs, perr := loadGrokMessagesCached(h.Path)
			if perr != nil {
				select {
				case ch <- Event{Err: perr}:
				case <-ctx.Done():
				}
				return
			}
			if truncated {
				clear(sentDigests)
				select {
				case ch <- Event{Reset: true}:
				case <-ctx.Done():
					return
				}
			}
			startIdx := 0
			if !truncated && len(msgs) > 24 && len(sentDigests) > 16 && len(msgs) >= len(sentDigests) {
				startIdx = len(sentDigests) - 16
			}
			for i := startIdx; i < len(msgs); i++ {
				m := msgs[i]
				d := messageDigest(m)
				if prev, ok := sentDigests[m.Seq]; !ok || prev != d {
					select {
					case ch <- Event{Message: m}:
					case <-ctx.Done():
						return
					}
					sentDigests[m.Seq] = d
				}
			}
		}

		for {
			select {
			case <-ctx.Done():
				return
			case ev, ok := <-watcher.Events:
				if !ok {
					return
				}
				if filepath.Clean(ev.Name) == filepath.Clean(h.Path) {
					check()
				}
			case <-ticker.C:
				check()
			}
		}
	}()

	return ch, nil
}
