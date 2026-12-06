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
	"github.com/fsnotify/fsnotify"
)

// PiParser parses Pi agent v3 tree-structured JSONL transcripts.
type PiParser struct{}

// Provider returns "pi".
func (PiParser) Provider() string { return "pi" }

// Roots returns pi session directories (respecting PI_CODING_AGENT_SESSION_DIR and PI_CODING_AGENT_DIR).
func (PiParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	if dir := envOr(cfg, "PI_CODING_AGENT_SESSION_DIR"); dir != "" {
		return []string{expandHome(dir)}
	}
	agentDir := expandHome("~/.pi/agent")
	if d := envOr(cfg, "PI_CODING_AGENT_DIR"); d != "" {
		agentDir = expandHome(d)
	}
	if raw, err := os.ReadFile(filepath.Join(agentDir, "settings.json")); err == nil {
		var settings struct {
			SessionDir string `json:"sessionDir"`
		}
		if json.Unmarshal(raw, &settings) == nil && settings.SessionDir != "" {
			return []string{expandHome(settings.SessionDir)}
		}
	}
	return []string{filepath.Join(agentDir, "sessions")}
}

type piNode struct {
	Type      string `json:"type"`
	ID        string `json:"id"`
	ParentID  string `json:"parentId"`
	Cwd       string `json:"cwd"`
	Title     string `json:"title"`
	Timestamp string `json:"timestamp"`
	Message   *struct {
		Role       string          `json:"role"`
		Content    json.RawMessage `json:"content"`
		Model      string          `json:"model"`
		ToolCallID string          `json:"toolCallId"`
		ToolName   string          `json:"toolName"`
		IsError    bool            `json:"isError"`
		Timestamp  any             `json:"timestamp"`
	} `json:"message"`
}

type piParsed struct {
	id        string
	cwd       string
	title     string
	createdMs int64
	updatedMs int64
	chainIDs  []string
	msgs      []*sidekickv1.Message
}

func parsePiFile(path string) (piParsed, error) {
	f, err := os.Open(path)
	if err != nil {
		return piParsed{}, err
	}
	defer func() {
		_ = f.Close()
	}()

	var res piParsed
	nodes := make(map[string]piNode)
	var lastMsgID string

	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 8192), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var n piNode
		if err := json.Unmarshal([]byte(line), &n); err != nil {
			continue
		}
		ts := ParseTimestamp(n.Timestamp)
		if ts > 0 {
			if res.createdMs == 0 {
				res.createdMs = ts
			}
			if ts > res.updatedMs {
				res.updatedMs = ts
			}
		}
		if n.Type == "session" {
			if n.ID != "" {
				res.id = n.ID
			}
			if n.Cwd != "" {
				res.cwd = n.Cwd
			}
			continue
		}
		if n.Type == "title" {
			if t := Preview(n.Title); t != "" {
				res.title = t
			}
			continue
		}
		if n.ID != "" {
			nodes[n.ID] = n
			if n.Type == "message" && n.Message != nil {
				lastMsgID = n.ID
			}
		}
	}
	if err := scanner.Err(); err != nil {
		return piParsed{}, err
	}

	// Walk back from last message node along parentId to root.
	var chain []piNode
	visited := make(map[string]bool)
	cur := lastMsgID
	for cur != "" && !visited[cur] {
		visited[cur] = true
		n, ok := nodes[cur]
		if !ok {
			break
		}
		if n.Type == "message" && n.Message != nil {
			chain = append(chain, n)
		}
		cur = n.ParentID
	}
	// Reverse root -> leaf.
	for i, j := 0, len(chain)-1; i < j; i, j = i+1, j-1 {
		chain[i], chain[j] = chain[j], chain[i]
	}

	var seq uint64
	for _, n := range chain {
		msg := convertPiNode(n)
		if msg == nil {
			continue
		}
		seq++
		msg.Seq = seq
		res.msgs = append(res.msgs, msg)
		res.chainIDs = append(res.chainIDs, n.ID)
		if res.title == "" && msg.Role == sidekickv1.Role_ROLE_USER {
			for _, p := range msg.Parts {
				if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
					res.title = Preview(tp.Text)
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

func convertPiNode(n piNode) *sidekickv1.Message {
	m := n.Message
	if m == nil {
		return nil
	}
	ts := ParseTimestamp(n.Timestamp)
	if mts := ParseTimestamp(m.Timestamp); mts > 0 {
		ts = mts
	}

	var role sidekickv1.Role
	switch m.Role {
	case "user":
		role = sidekickv1.Role_ROLE_USER
	case "assistant":
		role = sidekickv1.Role_ROLE_ASSISTANT
	case "toolResult", "tool":
		role = sidekickv1.Role_ROLE_TOOL
	default:
		return nil
	}

	parts := parsePiParts(m.Content, role == sidekickv1.Role_ROLE_TOOL, m.ToolCallID, m.IsError)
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
	if len(parts) == 0 {
		return nil
	}
	return &sidekickv1.Message{
		Id:            n.ID,
		Role:          role,
		Parts:         parts,
		CreatedUnixMs: ts,
		Model:         m.Model,
	}
}

func parsePiParts(raw json.RawMessage, isToolResult bool, toolCallID string, isError bool) []*sidekickv1.Part {
	if len(raw) == 0 {
		return nil
	}
	var str string
	if err := json.Unmarshal(raw, &str); err == nil {
		if str == "" {
			return nil
		}
		if isToolResult {
			out, trunc := TruncateOutput(str)
			return []*sidekickv1.Part{{
				Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId:    toolCallID,
					Output:    out,
					IsError:   isError,
					Truncated: trunc,
				}},
			}}
		}
		return []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: str}},
		}}
	}

	var blocks []struct {
		Type       string          `json:"type"`
		Text       string          `json:"text"`
		Thinking   string          `json:"thinking"`
		ID         string          `json:"id"`
		CallID     string          `json:"call_id"`
		Name       string          `json:"name"`
		Arguments  any             `json:"arguments"`
		Input      any             `json:"input"`
		ToolUseID  string          `json:"tool_use_id"`
		ToolCallID string          `json:"toolCallId"`
		Content    json.RawMessage `json:"content"`
		IsError    bool            `json:"isError"`
	}
	if err := json.Unmarshal(raw, &blocks); err != nil {
		return nil
	}

	if isToolResult {
		var sb strings.Builder
		for _, b := range blocks {
			if b.Text != "" {
				if sb.Len() > 0 {
					sb.WriteByte('\n')
				}
				sb.WriteString(b.Text)
			}
		}
		out, trunc := TruncateOutput(sb.String())
		return []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
				CallId:    toolCallID,
				Output:    out,
				IsError:   isError,
				Truncated: trunc,
			}},
		}}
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
		case "toolCall", "tool_call":
			cid := b.ID
			if cid == "" {
				cid = b.CallID
			}
			args := b.Arguments
			if args == nil {
				args = b.Input
			}
			parts = append(parts, &sidekickv1.Part{
				Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
					CallId:    cid,
					Name:      b.Name,
					InputJson: jsonString(args),
					Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
				}},
			})
		case "toolResult", "tool_result":
			cid := b.ToolCallID
			if cid == "" {
				cid = b.ToolUseID
			}
			out, trunc := TruncateOutput(flattenClaudeToolResult(b.Content))
			parts = append(parts, &sidekickv1.Part{
				Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId:    cid,
					Output:    out,
					IsError:   b.IsError,
					Truncated: trunc,
				}},
			})
		}
	}
	return parts
}

func readPiHeaderMeta(path string) (id, cwd string) {
	lines, err := readHeaderLines(path, 32*1024, 6)
	if err != nil {
		return "", ""
	}
	for _, line := range lines {
		var n piNode
		if json.Unmarshal([]byte(line), &n) != nil {
			continue
		}
		if n.Type == "session" {
			return n.ID, n.Cwd
		}
	}
	return "", ""
}

func parseTreeJSONLSummary(provider string, meta jsonlFileMeta) (*sidekickv1.HistoryEntry, string, string, error) {
	cacheKey := provider + "\x00" + meta.path
	if v, ok := historySummaryCache.Load(cacheKey); ok {
		c := v.(cachedHistorySummary)
		if c.size == meta.size && c.modNano == meta.modNano {
			return c.entry, c.id, c.cwd, nil
		}
	}
	var entry *sidekickv1.HistoryEntry
	var id, cwd string
	if meta.size <= fastSummaryFullParseLimit {
		parsed, err := parsePiFile(meta.path)
		if err != nil {
			return nil, "", "", err
		}
		id, cwd = parsed.id, parsed.cwd
		if parsed.id != "" {
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        parsed.id,
					Provider:  provider,
					Resumable: true,
				},
				Tool:          provider,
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
		process := func(lines []string, captureTitle bool) {
			for _, line := range lines {
				var n piNode
				if json.Unmarshal([]byte(line), &n) != nil {
					continue
				}
				if ts := ParseTimestamp(n.Timestamp); ts > 0 {
					if createdMs == 0 {
						createdMs = ts
					}
					if ts > updatedMs {
						updatedMs = ts
					}
				}
				switch n.Type {
				case "session":
					if n.ID != "" {
						id = n.ID
					}
					if n.Cwd != "" {
						cwd = n.Cwd
					}
				case "title":
					if t := Preview(n.Title); t != "" {
						title = t
					}
				case "message":
					if n.Message != nil {
						if msg := convertPiNode(n); msg != nil {
							if captureTitle && title == "" && msg.Role == sidekickv1.Role_ROLE_USER {
								for _, pt := range msg.Parts {
									if tp := pt.GetText(); tp != nil && tp.Text != "" {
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
			if estCount == 0 {
				estCount = 1
			}
			entry = &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        id,
					Provider:  provider,
					Resumable: true,
				},
				Tool:          provider,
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

// List enumerates recent pi conversations under root using cached head/tail summaries.
func (p PiParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	return listTreeJSONL(ctx, p.Provider(), root)
}

func listTreeJSONL(ctx context.Context, provider, root string) ([]*sidekickv1.HistoryEntry, error) {
	files, err := collectRecentJSONLFiles(ctx, root, fastListMaxScanFiles)
	if err != nil {
		return nil, err
	}
	entries := make([]*sidekickv1.HistoryEntry, 0, len(files))
	for _, f := range files {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		e, _, _, perr := parseTreeJSONLSummary(provider, f)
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

// Find locates the pi JSONL transcript for convID under root via header-only lookup.
func (p PiParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	return findTreeJSONL(ctx, p.Provider(), root, convID)
}

func findTreeJSONL(ctx context.Context, provider, root, convID string) (Handle, error) {
	files, err := collectRecentJSONLFiles(ctx, root, 0)
	if err != nil {
		return Handle{}, err
	}
	for _, f := range files {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		if strings.Contains(f.name, convID) {
			if id, cwd := readPiHeaderMeta(f.path); id == convID {
				return Handle{Provider: provider, ConversationID: convID, Path: f.path, Cwd: cwd, Resumable: true}, nil
			}
		}
	}
	for _, f := range files {
		if ctx.Err() != nil {
			return Handle{}, ctx.Err()
		}
		cacheKey := provider + "\x00" + f.path
		if v, ok := historySummaryCache.Load(cacheKey); ok {
			c := v.(cachedHistorySummary)
			if c.id == convID {
				return Handle{Provider: provider, ConversationID: convID, Path: f.path, Cwd: c.cwd, Resumable: true}, nil
			}
			if c.size == f.size && c.modNano == f.modNano && c.id != "" {
				continue
			}
		}
		if id, cwd := readPiHeaderMeta(f.path); id == convID {
			return Handle{Provider: provider, ConversationID: convID, Path: f.path, Cwd: cwd, Resumable: true}, nil
		}
	}
	return Handle{}, ErrNotFound
}

func loadTreeJSONLMessagesCached(provider, path string) ([]*sidekickv1.Message, []string, error) {
	return loadOrParseTranscript(provider, path, func() ([]*sidekickv1.Message, []string, error) {
		parsed, err := parsePiFile(path)
		if err != nil {
			return nil, nil, err
		}
		return parsed.msgs, parsed.chainIDs, nil
	})
}

// Messages returns normalized messages on the flattened main chain.
func (PiParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	return messagesTreeJSONL("pi", h, afterSeq, beforeSeq, limit)
}

func messagesTreeJSONL(provider string, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, _, err := loadTreeJSONLMessagesCached(provider, h.Path)
	if err != nil {
		return nil, false, err
	}
	paged, more := paginateMessagesBefore(msgs, afterSeq, beforeSeq, limit)
	return paged, more, nil
}

// Watch watches the pi JSONL transcript, emitting Reset when truncated or switched to a forked branch.
func (PiParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchTreeJSONL(ctx, "pi", h)
}

func watchTreeJSONL(ctx context.Context, provider string, h Handle) (<-chan Event, error) {
	ch := make(chan Event, 32)
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return nil, err
	}
	_ = watcher.Add(filepath.Dir(h.Path))
	_ = watcher.Add(h.Path)

	prevSig := statSig(h.Path)
	initMsgs, prevChain, err := loadTreeJSONLMessagesCached(provider, h.Path)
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
		// Use a short ticker alongside fsnotify so branch changes/truncations are caught <200ms.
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

			msgs, chainIDs, err := loadTreeJSONLMessagesCached(provider, h.Path)
			if err != nil {
				select {
				case ch <- Event{Err: err}:
				case <-ctx.Done():
				}
				return
			}
			prefixMatches := len(chainIDs) >= len(prevChain)
			if prefixMatches {
				for i := range prevChain {
					if chainIDs[i] != prevChain[i] {
						prefixMatches = false
						break
					}
				}
			}
			reset := truncated || !prefixMatches
			if reset {
				clear(sentDigests)
				select {
				case ch <- Event{Reset: true}:
				case <-ctx.Done():
					return
				}
			}
			startIdx := 0
			if !reset && len(msgs) > 24 && len(sentDigests) > 16 && len(msgs) >= len(sentDigests) {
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
			prevChain = chainIDs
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
