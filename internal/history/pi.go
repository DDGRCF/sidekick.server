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
	case "system":
		role = sidekickv1.Role_ROLE_SYSTEM
	case "toolResult", "tool":
		role = sidekickv1.Role_ROLE_TOOL
	default:
		return nil
	}

	parts := parsePiParts(m.Content, role == sidekickv1.Role_ROLE_TOOL, m.ToolCallID, m.IsError)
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

// List enumerates pi conversations under root.
func (p PiParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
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
		parsed, perr := parsePiFile(path)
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

// Find locates the pi JSONL transcript for convID under root.
func (p PiParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	var found Handle
	_ = filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(d.Name(), ".jsonl") {
			return nil
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		parsed, perr := parsePiFile(path)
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

// Messages returns normalized messages on the flattened main chain.
func (PiParser) Messages(_ context.Context, h Handle, afterSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	parsed, err := parsePiFile(h.Path)
	if err != nil {
		return nil, false, err
	}
	msgs, more := paginateMessages(parsed.msgs, afterSeq, limit)
	return msgs, more, nil
}

// Watch watches the pi JSONL transcript, emitting Reset when truncated or switched to a forked branch.
func (PiParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	ch := make(chan Event, 32)
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return nil, err
	}
	_ = watcher.Add(filepath.Dir(h.Path))
	_ = watcher.Add(h.Path)

	prevSig := statSig(h.Path)
	initial, err := parsePiFile(h.Path)
	if err != nil {
		_ = watcher.Close()
		return nil, err
	}
	prevChain := initial.chainIDs

	go func() {
		defer close(ch)
		defer func() {
			_ = watcher.Close()
		}()
		// Use a short ticker alongside fsnotify so branch changes/truncations are caught <200ms.
		ticker := fsnotifyTicker(100)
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

			parsed, err := parsePiFile(h.Path)
			if err != nil {
				select {
				case ch <- Event{Err: err}:
				case <-ctx.Done():
				}
				return
			}
			prefixMatches := len(parsed.chainIDs) >= len(prevChain)
			if prefixMatches {
				for i := range prevChain {
					if parsed.chainIDs[i] != prevChain[i] {
						prefixMatches = false
						break
					}
				}
			}
			if truncated || !prefixMatches {
				prevChain = nil
				select {
				case ch <- Event{Reset: true}:
				case <-ctx.Done():
					return
				}
			}
			start := len(prevChain)
			for i := start; i < len(parsed.msgs); i++ {
				select {
				case ch <- Event{Message: parsed.msgs[i]}:
				case <-ctx.Done():
					return
				}
			}
			prevChain = parsed.chainIDs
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
