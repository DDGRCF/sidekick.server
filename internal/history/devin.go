package history

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"sync"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	_ "modernc.org/sqlite" // register sqlite driver
)

type cachedDevinSummary struct {
	ino         uint64
	cwd         string
	title       string
	updatedAt   int64
	mainChainID int64
	entry       *sidekickv1.HistoryEntry
}

var (
	devinSummaryMu    sync.Mutex
	devinSummaryCache = make(map[string]cachedDevinSummary)
)

// DevinParser parses Devin CLI sessions stored in ~/.local/share/devin/cli/sessions.db.
type DevinParser struct{}

// Provider returns "devin".
func (DevinParser) Provider() string { return "devin" }

// Roots returns the devin sessions.db file path(s).
func (DevinParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	return []string{expandHome("~/.local/share/devin/cli/sessions.db")}
}

func openDevinRO(dbPath string) (*sql.DB, error) {
	if _, err := os.Stat(dbPath); err != nil {
		return nil, err
	}
	dsn := fmt.Sprintf("file:%s?mode=ro&_pragma=busy_timeout(3000)", dbPath)
	return sql.Open("sqlite", dsn)
}

type devinNode struct {
	rowID    int64
	nodeID   int64
	parentID sql.NullInt64
	rawMsg   string
	created  int64
}

type devinChatMsg struct {
	MessageID  string `json:"message_id"`
	Role       string `json:"role"`
	Content    string `json:"content"`
	ToolCallID string `json:"tool_call_id"`
	Thinking   any    `json:"thinking"`
	ToolCalls  []struct {
		ID        string `json:"id"`
		Name      string `json:"name"`
		Arguments any    `json:"arguments"`
		Kind      string `json:"kind"`
	} `json:"tool_calls"`
}

// List queries Devin sessions (hidden = 0) sorted by last_activity_at descending.
func (p DevinParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	db, err := openDevinRO(root)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	defer func() {
		_ = db.Close()
	}()

	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = tx.Rollback()
	}()

	rows, err := tx.QueryContext(ctx, `
		SELECT s.id, s.working_directory, s.model, s.created_at, s.last_activity_at, COALESCE(s.title, ''), COALESCE(s.main_chain_id, 0)
		FROM sessions s
		WHERE COALESCE(s.hidden, 0) = 0
		ORDER BY s.last_activity_at DESC`)
	if err != nil {
		return nil, err
	}
	defer func() {
		_ = rows.Close()
	}()

	type sessRow struct {
		id, cwd, model, title string
		createdAt, updatedAt  int64
		mainChainID           int64
	}
	var list []sessRow
	for rows.Next() {
		var r sessRow
		if err := rows.Scan(&r.id, &r.cwd, &r.model, &r.createdAt, &r.updatedAt, &r.title, &r.mainChainID); err != nil {
			return nil, err
		}
		list = append(list, r)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	rootSig := statSig(root)
	entries := make([]*sidekickv1.HistoryEntry, 0, len(list))
	for _, r := range list {
		cacheKey := root + "\x00" + r.id
		devinSummaryMu.Lock()
		cached, hit := devinSummaryCache[cacheKey]
		devinSummaryMu.Unlock()
		if hit && cached.ino == rootSig.ino && cached.mainChainID == r.mainChainID &&
			cached.updatedAt == r.updatedAt && cached.title == r.title && cached.cwd == r.cwd {
			entries = append(entries, cached.entry)
			continue
		}
		msgs, _, _ := loadDevinChainTx(ctx, tx, r.id, r.model, r.mainChainID)
		entry := &sidekickv1.HistoryEntry{
			Conversation: &sidekickv1.Conversation{
				Id:        r.id,
				Provider:  p.Provider(),
				Resumable: true,
			},
			Tool:          p.Provider(),
			Cwd:           r.cwd,
			Title:         r.title,
			CreatedUnixMs: ParseTimestamp(r.createdAt),
			UpdatedUnixMs: ParseTimestamp(r.updatedAt),
			MessageCount:  uint32(len(msgs)),
			Preview:       lastPreview(msgs),
		}
		devinSummaryMu.Lock()
		devinSummaryCache[cacheKey] = cachedDevinSummary{
			ino:         rootSig.ino,
			cwd:         r.cwd,
			title:       r.title,
			updatedAt:   r.updatedAt,
			mainChainID: r.mainChainID,
			entry:       entry,
		}
		devinSummaryMu.Unlock()
		entries = append(entries, entry)
	}
	return entries, nil
}

// Find checks whether convID exists in Devin's sessions.db.
func (p DevinParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	db, err := openDevinRO(root)
	if err != nil {
		if os.IsNotExist(err) {
			return Handle{}, ErrNotFound
		}
		return Handle{}, err
	}
	defer func() {
		_ = db.Close()
	}()

	var cwd string
	err = db.QueryRowContext(ctx, `SELECT working_directory FROM sessions WHERE id = ?`, convID).Scan(&cwd)
	if err == sql.ErrNoRows {
		return Handle{}, ErrNotFound
	}
	if err != nil {
		return Handle{}, err
	}
	return Handle{Provider: p.Provider(), ConversationID: convID, Path: root, Cwd: cwd, Resumable: true}, nil
}

func loadDevinChain(ctx context.Context, dbPath, convID string) ([]*sidekickv1.Message, int64, int64, error) {
	db, err := openDevinRO(dbPath)
	if err != nil {
		return nil, 0, 0, err
	}
	defer func() {
		_ = db.Close()
	}()
	return loadDevinChainWithDB(ctx, db, dbPath, convID)
}

func loadDevinChainWithDB(ctx context.Context, db *sql.DB, dbPath, convID string) ([]*sidekickv1.Message, int64, int64, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, 0, 0, err
	}
	defer func() {
		_ = tx.Rollback()
	}()

	var model string
	var mainChainID sql.NullInt64
	var maxRowProbe int64
	err = tx.QueryRowContext(ctx, `
		SELECT
			s.model,
			s.main_chain_id,
			COALESCE((SELECT MAX(row_id) FROM message_nodes WHERE session_id = ?), 0)
		FROM sessions s WHERE s.id = ?`, convID, convID).Scan(&model, &mainChainID, &maxRowProbe)
	if err == sql.ErrNoRows {
		return nil, 0, 0, ErrNotFound
	}
	if err != nil {
		return nil, 0, 0, err
	}
	if !mainChainID.Valid {
		return nil, 0, 0, nil
	}
	sig := statSig(dbPath)
	cacheKey := fmt.Sprintf("devin\x00%s\x00%d\x00%s", dbPath, sig.ino, convID)
	if msgs, _, hit := parsedTranscriptCache.get(cacheKey, maxRowProbe, mainChainID.Int64); hit {
		return msgs, mainChainID.Int64, maxRowProbe, nil
	}
	msgs, maxRowID, err := loadDevinChainTx(ctx, tx, convID, model, mainChainID.Int64)
	if err == nil {
		parsedTranscriptCache.put(cacheKey, maxRowID, mainChainID.Int64, msgs, nil)
	}
	return msgs, mainChainID.Int64, maxRowID, err
}

func loadDevinChainTx(ctx context.Context, tx *sql.Tx, convID, model string, mainChainID int64) ([]*sidekickv1.Message, int64, error) {
	if mainChainID == 0 {
		return nil, 0, nil
	}
	// Devin's message_nodes accumulates shadow sibling rows — on real sessions
	// only a small fraction of rows belong to the main chain (measured: 262 of
	// 4594 rows, 2MB of 53MB). Walking the chain with a recursive CTE instead of
	// scanning every session row cuts the per-poll cost by two orders of
	// magnitude, which is what makes a 120ms watch cadence viable at all.
	// The depth cap both bounds the work and breaks cycles, which corrupt DBs
	// could otherwise use to recurse forever (SQLite does not detect them).
	rows, err := tx.QueryContext(ctx, `
		WITH RECURSIVE chain(depth, row_id, node_id, parent_node_id, chat_message, created_at) AS (
			SELECT 1, row_id, node_id, parent_node_id, chat_message, created_at
			FROM message_nodes
			WHERE session_id = ? AND node_id = ?
			UNION ALL
			SELECT c.depth + 1, m.row_id, m.node_id, m.parent_node_id, m.chat_message, m.created_at
			FROM message_nodes m
			JOIN chain c ON m.node_id = c.parent_node_id AND m.session_id = ?
			WHERE c.depth < 100000
		)
		SELECT row_id, node_id, parent_node_id, chat_message, created_at
		FROM chain
		ORDER BY depth DESC`, convID, mainChainID, convID)
	if err != nil {
		return nil, 0, err
	}
	defer func() {
		_ = rows.Close()
	}()

	var chain []devinNode
	var maxRowID int64
	for rows.Next() {
		var n devinNode
		if err := rows.Scan(&n.rowID, &n.nodeID, &n.parentID, &n.rawMsg, &n.created); err != nil {
			return nil, 0, err
		}
		if n.rowID > maxRowID {
			maxRowID = n.rowID
		}
		chain = append(chain, n)
	}
	if err := rows.Err(); err != nil {
		return nil, 0, err
	}

	msgs := make([]*sidekickv1.Message, 0, len(chain))
	var seq uint64
	for _, n := range chain {
		m := parseDevinChatMessage(n, model)
		if m == nil {
			continue
		}
		seq++
		m.Seq = seq
		msgs = append(msgs, m)
	}
	reconcileToolCallStatuses(msgs)
	return msgs, maxRowID, nil
}

func parseDevinChatMessage(n devinNode, model string) *sidekickv1.Message {
	var cm devinChatMsg
	if err := json.Unmarshal([]byte(n.rawMsg), &cm); err != nil {
		return nil
	}
	var role sidekickv1.Role
	switch strings.ToLower(cm.Role) {
	case "user":
		role = sidekickv1.Role_ROLE_USER
	case "assistant":
		role = sidekickv1.Role_ROLE_ASSISTANT
	case "system":
		return nil
	case "tool":
		role = sidekickv1.Role_ROLE_TOOL
	default:
		return nil
	}

	var parts []*sidekickv1.Part
	if th := extractDevinThinking(cm.Thinking); th != "" {
		parts = append(parts, &sidekickv1.Part{
			Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: th}},
		})
	}
	if cm.Content != "" {
		if role == sidekickv1.Role_ROLE_TOOL {
			out, trunc := TruncateOutput(cm.Content)
			parts = append(parts, &sidekickv1.Part{
				Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId:    cm.ToolCallID,
					Output:    out,
					Truncated: trunc,
				}},
			})
		} else {
			txt := cm.Content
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
	for _, tc := range cm.ToolCalls {
		parts = append(parts, &sidekickv1.Part{
			Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
				CallId:    tc.ID,
				Name:      tc.Name,
				InputJson: jsonString(tc.Arguments),
				Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED,
			}},
		})
	}
	if len(parts) == 0 {
		return nil
	}
	return &sidekickv1.Message{
		Id:            cm.MessageID,
		Role:          role,
		Parts:         parts,
		CreatedUnixMs: ParseTimestamp(n.created),
		Model:         model,
	}
}

func extractDevinThinking(v any) string {
	switch tv := v.(type) {
	case string:
		return tv
	case map[string]any:
		if s, ok := tv["thinking"].(string); ok {
			return s
		}
		if s, ok := tv["text"].(string); ok {
			return s
		}
	}
	return ""
}

// Messages loads the main chain for h and paginates after afterSeq.
func (DevinParser) Messages(ctx context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, _, _, err := loadDevinChain(ctx, h.Path, h.ConversationID)
	if err != nil {
		return nil, false, err
	}
	out, more := paginateMessagesBefore(msgs, afterSeq, beforeSeq, limit)
	return out, more, nil
}

func devinProbeDB(ctx context.Context, db *sql.DB, convID string) (maxRow int64, chainID int64, err error) {
	err = db.QueryRowContext(ctx, `
		SELECT
			COALESCE((SELECT MAX(row_id) FROM message_nodes WHERE session_id = ?), 0),
			COALESCE((SELECT main_chain_id FROM sessions WHERE id = ?), 0)`, convID, convID).
		Scan(&maxRow, &chainID)
	return maxRow, chainID, err
}

// Watch polls Devin's WAL SQLite DB for new main-chain nodes or main_chain_id switches.
func (DevinParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	db, err := openDevinRO(h.Path)
	if err != nil {
		return nil, err
	}
	// The probe baseline must be captured BEFORE the initial chain load: any
	// write landing between the two is then still visible as a probe mismatch
	// on the first tick.
	probeRow, probeChain, _ := devinProbeDB(ctx, db, h.ConversationID)
	msgs, _, lastRowID, err := loadDevinChainWithDB(ctx, db, h.Path, h.ConversationID)
	if err != nil {
		_ = db.Close()
		return nil, err
	}
	prevIDs := make([]string, len(msgs))
	sentDigests := make(map[uint64][32]byte, len(msgs))
	for i, m := range msgs {
		prevIDs[i] = m.Id
		sentDigests[m.Seq] = messageDigest(m)
	}

	ch := make(chan Event, 32)
	go func() {
		defer close(ch)
		defer func() {
			if db != nil {
				_ = db.Close()
			}
		}()
		ticker := time.NewTicker(120 * time.Millisecond)
		defer ticker.Stop()

		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				if db == nil {
					reopened, oerr := openDevinRO(h.Path)
					if oerr != nil {
						continue
					}
					db = reopened
				}
				// Cheap probe first: the full reload below is expensive even with
				// the recursive chain walk, and most ticks see no writes at all.
				curProbeRow, curProbeChain, perr := devinProbeDB(ctx, db, h.ConversationID)
				if perr != nil {
					_ = db.Close()
					db = nil
					continue
				}
				if curProbeRow == probeRow && curProbeChain == probeChain {
					continue
				}
				probeRow, probeChain = curProbeRow, curProbeChain

				curMsgs, _, curMaxRow, err := loadDevinChainWithDB(ctx, db, h.Path, h.ConversationID)
				if err != nil {
					continue
				}
				if curMaxRow == lastRowID && len(curMsgs) == len(prevIDs) {
					continue
				}
				lastRowID = curMaxRow

				prefixMatches := len(curMsgs) >= len(prevIDs)
				if prefixMatches {
					for i := range prevIDs {
						if curMsgs[i].Id != prevIDs[i] {
							prefixMatches = false
							break
						}
					}
				}
				if !prefixMatches {
					clear(sentDigests)
					select {
					case ch <- Event{Reset: true}:
					case <-ctx.Done():
						return
					}
				}
				startIdx := 0
				if prefixMatches && len(curMsgs) > 24 && len(prevIDs) > 16 {
					startIdx = len(prevIDs) - 16
				}
				for i := startIdx; i < len(curMsgs); i++ {
					m := curMsgs[i]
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
				prevIDs = make([]string, len(curMsgs))
				for i, m := range curMsgs {
					prevIDs[i] = m.Id
				}
			}
		}
	}()
	return ch, nil
}
