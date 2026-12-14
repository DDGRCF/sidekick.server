package history

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// OpenCodeParser reads OpenCode's SQLite store (~/.local/share/opencode/opencode.db):
// one `session` row per conversation and per-message `part` rows holding text,
// reasoning and tool state. Reading the database instead of the CLI keeps the
// inventory global — `opencode session list` is project (cwd) scoped, so it would
// hide every conversation outside the bridge's own working directory.
type OpenCodeParser struct{}

const (
	// Throwaway /btw runs are tagged with this title and hidden from the list.
	opencodeBtwTitle  = "sidekick btw"
	opencodeListMax   = 300
	opencodeWatchTick = 900 * time.Millisecond
)

// Provider returns "opencode".
func (OpenCodeParser) Provider() string { return "opencode" }

// Roots returns the OpenCode database path (configurable through ToolCfg.Root).
func (OpenCodeParser) Roots(cfg ToolCfg) []string {
	if root := strings.TrimSpace(cfg.Root); root != "" {
		return []string{expandHome(root)}
	}
	if dir := strings.TrimSpace(envOr(cfg, "OPENCODE_DATA")); dir != "" {
		return []string{filepath.Join(expandHome(dir), "opencode.db")}
	}
	if data := strings.TrimSpace(os.Getenv("XDG_DATA_HOME")); data != "" {
		return []string{filepath.Join(data, "opencode", "opencode.db")}
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return nil
	}
	return []string{filepath.Join(home, ".local", "share", "opencode", "opencode.db")}
}

func openOpenCodeRO(dbPath string) (*sql.DB, error) {
	if _, err := os.Stat(dbPath); err != nil {
		return nil, err
	}
	dsn := fmt.Sprintf("file:%s?mode=ro&_pragma=busy_timeout(3000)", dbPath)
	return sql.Open("sqlite", dsn)
}

// List enumerates OpenCode sessions newest first.
func (p OpenCodeParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	db, err := openOpenCodeRO(root)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		return nil, err
	}
	defer func() { _ = db.Close() }()

	rows, err := db.QueryContext(ctx, `
		SELECT id, COALESCE(directory, ''), COALESCE(title, ''), time_created, time_updated
		FROM session
		WHERE COALESCE(time_archived, 0) = 0 AND parent_id IS NULL
		ORDER BY time_updated DESC
		LIMIT ?`, opencodeListMax)
	if err != nil {
		return nil, err
	}
	defer func() { _ = rows.Close() }()

	var out []*sidekickv1.HistoryEntry
	for rows.Next() {
		var (
			id, cwd, title string
			created, upd   int64
		)
		if err := rows.Scan(&id, &cwd, &title, &created, &upd); err != nil {
			return nil, err
		}
		if strings.EqualFold(strings.TrimSpace(title), opencodeBtwTitle) {
			continue
		}
		out = append(out, &sidekickv1.HistoryEntry{
			Conversation: &sidekickv1.Conversation{
				Id:        id,
				Provider:  "opencode",
				Resumable: true,
			},
			Tool:          "opencode",
			Cwd:           cwd,
			Title:         Preview(title),
			CreatedUnixMs: created,
			UpdatedUnixMs: upd,
		})
	}
	return out, rows.Err()
}

// Find locates one OpenCode session in the database.
func (p OpenCodeParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	convID = strings.TrimSpace(convID)
	if !strings.HasPrefix(convID, "ses_") {
		return Handle{}, ErrNotFound
	}
	db, err := openOpenCodeRO(root)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return Handle{}, ErrNotFound
		}
		return Handle{}, err
	}
	defer func() { _ = db.Close() }()

	var cwd, title string
	err = db.QueryRowContext(ctx,
		`SELECT COALESCE(directory, ''), COALESCE(title, '') FROM session WHERE id = ?`, convID).
		Scan(&cwd, &title)
	if errors.Is(err, sql.ErrNoRows) {
		return Handle{}, ErrNotFound
	}
	if err != nil {
		return Handle{}, err
	}
	if strings.EqualFold(strings.TrimSpace(title), opencodeBtwTitle) {
		return Handle{}, ErrNotFound
	}
	return Handle{Provider: "opencode", ConversationID: convID, Path: root, Cwd: cwd, Resumable: true}, nil
}

type opencodePartRow struct {
	MessageID string
	Data      string
}

// AllMessages loads the transcript once for runtime resume instead of
// loading and decoding the database once per 500-message page.
func (OpenCodeParser) AllMessages(ctx context.Context, h Handle) ([]*sidekickv1.Message, error) {
	return loadOpencodeMessages(ctx, h.Path, h.ConversationID)
}

// Messages returns one page of messages around the given cursors, plus whether more
// history remains outside the page.
func (p OpenCodeParser) Messages(ctx context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, err := p.AllMessages(ctx, h)
	if err != nil {
		return nil, false, err
	}
	paged, more := paginateMessagesBefore(msgs, afterSeq, beforeSeq, limit)
	return paged, more, nil
}

func loadOpencodeMessages(ctx context.Context, root, convID string) ([]*sidekickv1.Message, error) {
	db, err := openOpenCodeRO(root)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil, ErrNotFound
		}
		return nil, err
	}
	defer func() { _ = db.Close() }()

	msgRows, err := db.QueryContext(ctx,
		`SELECT id, time_created, data FROM message WHERE session_id = ? ORDER BY time_created, id`, convID)
	if err != nil {
		return nil, err
	}
	type messageRow struct {
		id      string
		created int64
		data    string
	}
	var rows []messageRow
	for msgRows.Next() {
		var r messageRow
		if err := msgRows.Scan(&r.id, &r.created, &r.data); err != nil {
			_ = msgRows.Close()
			return nil, err
		}
		rows = append(rows, r)
	}
	_ = msgRows.Close()
	if err := msgRows.Err(); err != nil {
		return nil, err
	}
	if len(rows) == 0 {
		return nil, nil
	}

	parts := map[string][]string{}
	partRows, err := db.QueryContext(ctx,
		`SELECT message_id, data FROM part WHERE session_id = ? ORDER BY time_created, id`, convID)
	if err != nil {
		return nil, err
	}
	for partRows.Next() {
		var pr opencodePartRow
		if err := partRows.Scan(&pr.MessageID, &pr.Data); err != nil {
			_ = partRows.Close()
			return nil, err
		}
		parts[pr.MessageID] = append(parts[pr.MessageID], pr.Data)
	}
	_ = partRows.Close()
	if err := partRows.Err(); err != nil {
		return nil, err
	}

	var out []*sidekickv1.Message
	var seq uint64
	for _, row := range rows {
		for _, msg := range convertOpencodeMessage(row.id, row.created, row.data, parts[row.id]) {
			seq++
			msg.Seq = seq
			out = append(out, msg)
		}
	}
	reconcileToolCallStatuses(out)
	return out, nil
}

type opencodeMessageData struct {
	Role  string `json:"role"`
	Model struct {
		ID         string `json:"modelID"`
		ProviderID string `json:"providerID"`
	} `json:"model"`
	Time struct {
		Created int64 `json:"created"`
	} `json:"time"`
}

type opencodePartData struct {
	Type   string `json:"type"`
	Text   string `json:"text"`
	Tool   string `json:"tool"`
	CallID string `json:"callID"`
	State  struct {
		Status string          `json:"status"`
		Input  json.RawMessage `json:"input"`
		Output string          `json:"output"`
	} `json:"state"`
}

func convertOpencodeMessage(id string, created int64, raw string, partData []string) []*sidekickv1.Message {
	var data opencodeMessageData
	if err := json.Unmarshal([]byte(raw), &data); err != nil {
		return nil
	}
	var role sidekickv1.Role
	switch strings.ToLower(strings.TrimSpace(data.Role)) {
	case "user":
		role = sidekickv1.Role_ROLE_USER
	case "assistant":
		role = sidekickv1.Role_ROLE_ASSISTANT
	default:
		return nil
	}
	var parts []*sidekickv1.Part
	var results []*sidekickv1.Part
	for _, rawPart := range partData {
		var p opencodePartData
		if err := json.Unmarshal([]byte(rawPart), &p); err != nil {
			continue
		}
		switch p.Type {
		case "text":
			if strings.TrimSpace(p.Text) == "" {
				continue
			}
			parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: p.Text}}})
		case "reasoning":
			if strings.TrimSpace(p.Text) == "" {
				continue
			}
			parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: p.Text}}})
		case "tool":
			call, result := convertOpencodeTool(p)
			if call != nil {
				parts = append(parts, call)
			}
			if result != nil {
				// Tool results travel as their own ROLE_TOOL message so the shared
				// reconciler can pair them with the call and settle its status.
				results = append(results, result)
			}
		}
	}
	if len(parts) == 0 && len(results) == 0 {
		return nil
	}
	ts := data.Time.Created
	if ts == 0 {
		ts = created
	}
	model := data.Model.ID
	if data.Model.ProviderID != "" && model != "" {
		model = data.Model.ProviderID + "/" + model
	}
	out := []*sidekickv1.Message{{
		Id:            id,
		Role:          role,
		Parts:         parts,
		CreatedUnixMs: ts,
		Model:         model,
	}}
	for _, result := range results {
		out = append(out, &sidekickv1.Message{
			Id:            id + "-" + result.GetToolResult().GetCallId(),
			Role:          sidekickv1.Role_ROLE_TOOL,
			Parts:         []*sidekickv1.Part{result},
			CreatedUnixMs: ts,
			Model:         model,
		})
	}
	return out
}

func convertOpencodeTool(p opencodePartData) (*sidekickv1.Part, *sidekickv1.Part) {
	callID := strings.TrimSpace(p.CallID)
	if callID == "" {
		return nil, nil
	}
	status := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
	switch p.State.Status {
	case "completed":
		status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
	case "error":
		status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
	}
	call := &sidekickv1.Part{Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
		CallId:    callID,
		Name:      p.Tool,
		InputJson: jsonString(p.State.Input),
		Status:    status,
	}}}
	if strings.TrimSpace(p.State.Output) == "" {
		return call, nil
	}
	out, truncated := TruncateOutput(p.State.Output)
	return call, &sidekickv1.Part{Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
		CallId:    callID,
		Output:    out,
		IsError:   p.State.Status == "error",
		Truncated: truncated,
	}}}
}

// Watch polls the session's stored part count and re-reads on change.
func (p OpenCodeParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	ch := make(chan Event, 32)
	go func() {
		defer close(ch)
		sent := map[uint64][32]byte{}
		ticker := time.NewTicker(opencodeWatchTick)
		defer ticker.Stop()
		var lastSig string
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
			}
			sig, err := opencodeWatchSignature(ctx, h.Path, h.ConversationID)
			if err != nil || sig == lastSig {
				continue
			}
			lastSig = sig
			msgs, err := p.AllMessages(ctx, h)
			if err != nil {
				continue
			}
			sort.SliceStable(msgs, func(i, j int) bool { return msgs[i].Seq < msgs[j].Seq })
			for _, m := range msgs {
				digest := messageDigest(m)
				if prev, ok := sent[m.Seq]; ok && prev == digest {
					continue
				}
				sent[m.Seq] = digest
				select {
				case ch <- Event{Message: m}:
				case <-ctx.Done():
					return
				}
			}
		}
	}()
	return ch, nil
}

func opencodeWatchSignature(ctx context.Context, root, convID string) (string, error) {
	db, err := openOpenCodeRO(root)
	if err != nil {
		return "", err
	}
	defer func() { _ = db.Close() }()
	var count int64
	var latest int64
	err = db.QueryRowContext(ctx,
		`SELECT COUNT(*), COALESCE(MAX(time_updated), 0) FROM part WHERE session_id = ?`, convID).
		Scan(&count, &latest)
	if err != nil {
		return "", err
	}
	return fmt.Sprintf("%d:%d", count, latest), nil
}

// OpenCodeUsage reads the most recent usable model response, not the sum of
// all turns. A pending assistant row can already exist with zero token counts.
func OpenCodeUsage(ctx context.Context, path, conversation string) (string, string, *sidekickv1.ContextUsage) {
	if path == "" || conversation == "" {
		return "", "", nil
	}
	db, err := openOpenCodeRO(path)
	if err != nil {
		return "", "", nil
	}
	defer func() { _ = db.Close() }()
	rows, err := db.QueryContext(ctx, `SELECT json_extract(data,'$.providerID'),json_extract(data,'$.modelID'),json_extract(data,'$.tokens')
 FROM message WHERE session_id=? AND json_extract(data,'$.role')='assistant'
 ORDER BY time_created DESC,id DESC LIMIT 8`, conversation)
	if err != nil {
		return "", "", nil
	}
	defer func() { _ = rows.Close() }()
	for rows.Next() {
		var provider, model string
		var raw []byte
		if rows.Scan(&provider, &model, &raw) != nil {
			continue
		}
		var t struct {
			Total, Input, Output, Reasoning uint64
			Cache                           struct{ Read, Write uint64 }
		}
		if json.Unmarshal(raw, &t) != nil {
			continue
		}
		if t.Total == 0 {
			t.Total = t.Input + t.Output + t.Reasoning + t.Cache.Read + t.Cache.Write
		}
		if t.Total == 0 {
			continue
		}
		return provider, model, &sidekickv1.ContextUsage{UsedTokens: t.Total, InputTokens: t.Input, OutputTokens: t.Output, CacheReadTokens: t.Cache.Read, CacheWriteTokens: t.Cache.Write, Percent: -1}
	}
	return "", "", nil
}
