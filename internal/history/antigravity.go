package history

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	_ "modernc.org/sqlite" // register sqlite driver
)

// AntigravityParser parses Antigravity CLI (`agy`) conversations stored under
// ~/.gemini/antigravity-cli (conversation_summaries.db + brain/<id>/.system_generated/logs/transcript.jsonl).
type AntigravityParser struct{}

// Provider returns "antigravity".
func (AntigravityParser) Provider() string { return "antigravity" }

// Roots returns the Antigravity CLI state root directory(s).
func (AntigravityParser) Roots(cfg ToolCfg) []string {
	if cfg.Root != "" {
		return []string{expandHome(cfg.Root)}
	}
	if v := envOr(cfg, "ANTIGRAVITY_APPDATA_DIR"); v != "" {
		return []string{expandHome(v)}
	}
	return []string{expandHome("~/.gemini/antigravity-cli")}
}

var (
	agyUserRequestRe    = regexp.MustCompile(`(?s)<USER_REQUEST>\s*(.*?)\s*</USER_REQUEST>`)
	agyMetaTagsRe       = regexp.MustCompile(`(?s)<(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>.*?</(?:ADDITIONAL_METADATA|USER_SETTINGS_CHANGE)>`)
	agyTimestampLayouts = []string{
		time.RFC3339Nano,
		time.RFC3339,
		"2006-01-02 15:04:05.999999999Z07:00",
		"2006-01-02 15:04:05Z07:00",
		"2006-01-02 15:04:05.999999999",
		"2006-01-02 15:04:05",
	}
)

type antigravityLine struct {
	StepIndex *int   `json:"step_index"`
	Source    string `json:"source"`
	Type      string `json:"type"`
	Status    string `json:"status"`
	CreatedAt string `json:"created_at"`
	Model     string `json:"model"`
	Content   string `json:"content"`
	Error     any    `json:"error"`
	Thinking  string `json:"thinking"`
	ToolCalls []struct {
		Name string `json:"name"`
		Args any    `json:"args"`
	} `json:"tool_calls"`
}

func antigravityTranscriptPath(root, convID string) (string, error) {
	if convID == "" || filepath.Base(convID) != convID || strings.Contains(convID, "..") || strings.ContainsAny(convID, `/\`) {
		return "", ErrNotFound
	}
	return filepath.Join(root, "brain", convID, ".system_generated", "logs", "transcript.jsonl"), nil
}

func parseAntigravityTime(raw string) int64 {
	s := strings.TrimSpace(raw)
	if s == "" {
		return 0
	}
	for _, layout := range agyTimestampLayouts {
		if t, err := time.Parse(layout, s); err == nil {
			return t.UnixMilli()
		}
	}
	return 0
}

func parseAntigravityWorkspaceURI(rawJSON string) string {
	s := strings.TrimSpace(rawJSON)
	if s == "" {
		return ""
	}
	var uris []string
	if err := json.Unmarshal([]byte(s), &uris); err != nil {
		return ""
	}
	for _, u := range uris {
		u = strings.TrimSpace(u)
		if u == "" {
			continue
		}
		if strings.HasPrefix(u, "file://") {
			if parsed, err := url.Parse(u); err == nil && parsed.Path != "" {
				return parsed.Path
			}
			return strings.TrimPrefix(u, "file://")
		}
		if filepath.IsAbs(u) {
			return u
		}
	}
	return ""
}

func extractAntigravityUserPrompt(content string) string {
	if m := agyUserRequestRe.FindStringSubmatch(content); len(m) == 2 {
		return CleanUserPrompt(m[1])
	}
	cleaned := agyMetaTagsRe.ReplaceAllString(content, "")
	return CleanUserPrompt(cleaned)
}

func parseAntigravityTranscript(path string) (msgs []*sidekickv1.Message, title string, createdMs int64, updatedMs int64, err error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, "", 0, 0, err
	}
	defer func() {
		_ = f.Close()
	}()

	var records []antigravityLine
	posByStep := make(map[int]int)
	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 8192), 16*1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var raw antigravityLine
		if jerr := json.Unmarshal([]byte(line), &raw); jerr != nil {
			continue
		}
		// Antigravity re-appends updated snapshots with the same step_index as a step transitions.
		// Replace the previous snapshot in place while preserving chronological first-seen order.
		if raw.StepIndex != nil {
			idx := *raw.StepIndex
			if pos, ok := posByStep[idx]; ok {
				records[pos] = raw
				continue
			}
			posByStep[idx] = len(records)
		}
		records = append(records, raw)
	}
	if err := scanner.Err(); err != nil {
		return nil, "", 0, 0, err
	}

	var seq uint64
	var unpairedCallIDs []string
	pendingCallByID := make(map[string]*sidekickv1.ToolCallPart)
	finalizePending := func() {
		for id, tc := range pendingCallByID {
			if tc != nil && (tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING ||
				tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING) {
				tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			}
			delete(pendingCallByID, id)
		}
		unpairedCallIDs = unpairedCallIDs[:0]
	}

	for recIdx, raw := range records {
		ts := parseAntigravityTime(raw.CreatedAt)
		if ts > 0 {
			if createdMs == 0 {
				createdMs = ts
			}
			if ts > updatedMs {
				updatedMs = ts
			}
		}

		stepNum := recIdx
		if raw.StepIndex != nil {
			stepNum = *raw.StepIndex
		}
		msgID := fmt.Sprintf("step-%d", stepNum)
		switch {
		case raw.Type == "USER_INPUT" || raw.Source == "USER_EXPLICIT":
			finalizePending()
			txt := extractAntigravityUserPrompt(raw.Content)
			if txt == "" {
				continue
			}
			if title == "" {
				title = Preview(txt)
			}
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:  seq,
				Id:   msgID,
				Role: sidekickv1.Role_ROLE_USER,
				Parts: []*sidekickv1.Part{{
					Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}},
				}},
				CreatedUnixMs: ts,
			})

		case raw.Type == "PLANNER_RESPONSE" || (raw.Source == "MODEL" && (raw.Thinking != "" || len(raw.ToolCalls) > 0)):
			// Finalize any earlier step's unpaired tool calls (e.g. interrupted or internal calls
			// without GENERIC outputs) before registering the new step's pending calls.
			finalizePending()
			var parts []*sidekickv1.Part
			if thinking := strings.TrimSpace(raw.Thinking); thinking != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: thinking}},
				})
			}
			if txt := strings.TrimSpace(raw.Content); txt != "" {
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}},
				})
			}
			for i, tc := range raw.ToolCalls {
				callID := fmt.Sprintf("%s-tc-%d", msgID, i)
				unpairedCallIDs = append(unpairedCallIDs, callID)
				// PLANNER_RESPONSE often writes status="DONE" as soon as the model emits tool_calls;
				// keep each tool call RUNNING until its paired GENERIC result (or next step) arrives.
				tcPart := &sidekickv1.ToolCallPart{
					CallId:    callID,
					Name:      tc.Name,
					InputJson: jsonString(tc.Args),
					Status:    sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING,
				}
				pendingCallByID[callID] = tcPart
				parts = append(parts, &sidekickv1.Part{
					Kind: &sidekickv1.Part_ToolCall{ToolCall: tcPart},
				})
			}
			if len(parts) == 0 {
				continue
			}
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:           seq,
				Id:            msgID,
				Role:          sidekickv1.Role_ROLE_ASSISTANT,
				Parts:         parts,
				CreatedUnixMs: ts,
				Model:         raw.Model,
			})

		case raw.Source == "MODEL" && raw.Type == "GENERIC":
			var callID string
			if len(unpairedCallIDs) > 0 {
				callID = unpairedCallIDs[0]
				unpairedCallIDs = unpairedCallIDs[1:]
			}
			isErr := raw.Error != nil || strings.EqualFold(raw.Status, "ERROR") || strings.EqualFold(raw.Status, "FAILED")
			isRunning := !isErr && (strings.EqualFold(raw.Status, "RUNNING") || strings.EqualFold(raw.Status, "PENDING"))
			if tc := pendingCallByID[callID]; tc != nil {
				switch {
				case isErr:
					tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
					delete(pendingCallByID, callID)
				case isRunning:
					// Background commands write GENERIC status="RUNNING" without rewriting
					// this step later; keep callID in pendingCallByID so the next step finalizes it.
					tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
				default:
					tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
					delete(pendingCallByID, callID)
				}
			}
			out := strings.TrimSpace(raw.Content)
			if isErr {
				errText := jsonString(raw.Error)
				if out == "" {
					out = errText
				} else if errText != "" {
					out = out + "\n" + errText
				}
			}
			if out == "" {
				continue
			}
			out, trunc := TruncateOutput(out)
			seq++
			msgs = append(msgs, &sidekickv1.Message{
				Seq:  seq,
				Id:   msgID,
				Role: sidekickv1.Role_ROLE_TOOL,
				Parts: []*sidekickv1.Part{{
					Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
						CallId:    callID,
						Output:    out,
						IsError:   isErr,
						Truncated: trunc,
					}},
				}},
				CreatedUnixMs: ts,
			})

		case raw.Type == "SYSTEM_MESSAGE":
			// A background task completion system notification arrives only after all
			// foreground tool calls were paired; finalize remaining background RUNNING calls.
			if len(unpairedCallIDs) == 0 && len(pendingCallByID) > 0 {
				finalizePending()
			}

		case raw.Type == "CHECKPOINT":
			// Internal Antigravity checkpoint records are non-conversational metadata; omit from Chat.
			continue
		}
	}
	if info, err := os.Stat(path); err == nil && updatedMs == 0 {
		updatedMs = info.ModTime().UnixMilli()
	}
	return msgs, title, createdMs, updatedMs, nil
}

func queryAntigravitySummaries(ctx context.Context, root string) (rowsOut []struct {
	id        string
	title     string
	preview   string
	stepCount int
	updatedMs int64
	cwd       string
	parentID  string
}, ok bool, err error) {
	dbPath := filepath.Join(root, "conversation_summaries.db")
	if _, statErr := os.Stat(dbPath); statErr != nil {
		return nil, false, nil
	}
	dsn := fmt.Sprintf("file:%s?mode=ro&_pragma=busy_timeout(3000)", dbPath)
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return nil, false, err
	}
	defer func() {
		_ = db.Close()
	}()

	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, false, err
	}
	defer func() {
		_ = tx.Rollback()
	}()

	rows, err := tx.QueryContext(ctx, `
		SELECT conversation_id,
		       COALESCE(title, ''),
		       COALESCE(preview, ''),
		       COALESCE(step_count, 0),
		       COALESCE(last_modified_time, ''),
		       COALESCE(workspace_uris, ''),
		       COALESCE(parent_conversation_id, '')
		FROM conversation_summaries
		ORDER BY last_modified_time DESC`)
	if err != nil {
		return nil, false, err
	}
	defer func() {
		_ = rows.Close()
	}()

	for rows.Next() {
		var id, title, preview, modStr, urisJSON, parentID string
		var stepCount int
		if scanErr := rows.Scan(&id, &title, &preview, &stepCount, &modStr, &urisJSON, &parentID); scanErr != nil {
			return nil, false, scanErr
		}
		rowsOut = append(rowsOut, struct {
			id        string
			title     string
			preview   string
			stepCount int
			updatedMs int64
			cwd       string
			parentID  string
		}{
			id:        id,
			title:     title,
			preview:   preview,
			stepCount: stepCount,
			updatedMs: parseAntigravityTime(modStr),
			cwd:       parseAntigravityWorkspaceURI(urisJSON),
			parentID:  parentID,
		})
	}
	return rowsOut, true, rows.Err()
}

// List enumerates Antigravity CLI conversations under root.
func (p AntigravityParser) List(ctx context.Context, root string) ([]*sidekickv1.HistoryEntry, error) {
	if _, err := os.Stat(root); os.IsNotExist(err) {
		return nil, nil
	}
	summaries, hasDB, err := queryAntigravitySummaries(ctx, root)
	if err == nil && hasDB {
		entries := make([]*sidekickv1.HistoryEntry, 0, len(summaries))
		seen := make(map[string]bool, len(summaries))
		for _, s := range summaries {
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			if strings.TrimSpace(s.parentID) != "" {
				continue
			}
			tpath, perr := antigravityTranscriptPath(root, s.id)
			if perr != nil {
				continue
			}
			if info, statErr := os.Stat(tpath); statErr != nil || info.IsDir() {
				continue
			}
			seen[s.id] = true
			title := strings.TrimSpace(s.title)
			if title == "" {
				title = Preview(s.preview)
			}
			count := uint32(0)
			if s.stepCount > 0 {
				count = uint32(s.stepCount)
			}
			entries = append(entries, &sidekickv1.HistoryEntry{
				Conversation: &sidekickv1.Conversation{
					Id:        s.id,
					Provider:  p.Provider(),
					Resumable: true,
				},
				Tool:          p.Provider(),
				Cwd:           s.cwd,
				Title:         title,
				CreatedUnixMs: s.updatedMs,
				UpdatedUnixMs: s.updatedMs,
				MessageCount:  count,
				Preview:       Preview(s.preview),
			})
		}
		sort.Slice(entries, func(i, j int) bool {
			return entries[i].UpdatedUnixMs > entries[j].UpdatedUnixMs
		})
		return entries, nil
	}

	// Fallback when no conversation_summaries.db is present (e.g. lightweight directory fixtures).
	brainDir := filepath.Join(root, "brain")
	dirEntries, err := os.ReadDir(brainDir)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, nil
		}
		return nil, err
	}
	var entries []*sidekickv1.HistoryEntry
	for _, de := range dirEntries {
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if !de.IsDir() {
			continue
		}
		convID := de.Name()
		tpath, perr := antigravityTranscriptPath(root, convID)
		if perr != nil {
			continue
		}
		msgs, title, createdMs, updatedMs, merr := parseAntigravityTranscript(tpath)
		if merr != nil || len(msgs) == 0 {
			continue
		}
		if title == "" {
			title = lastPreview(msgs)
		}
		entries = append(entries, &sidekickv1.HistoryEntry{
			Conversation: &sidekickv1.Conversation{
				Id:        convID,
				Provider:  p.Provider(),
				Resumable: true,
			},
			Tool:          p.Provider(),
			Title:         title,
			CreatedUnixMs: createdMs,
			UpdatedUnixMs: updatedMs,
			MessageCount:  uint32(len(msgs)),
			Preview:       lastPreview(msgs),
		})
	}
	sort.Slice(entries, func(i, j int) bool {
		return entries[i].UpdatedUnixMs > entries[j].UpdatedUnixMs
	})
	return entries, nil
}

// queryAntigravityWorkspaceURI looks up workspace_uris for a single conversation
// without scanning the entire conversation_summaries table.
func queryAntigravityWorkspaceURI(ctx context.Context, root, convID string) string {
	dbPath := filepath.Join(root, "conversation_summaries.db")
	if _, statErr := os.Stat(dbPath); statErr != nil {
		return ""
	}
	dsn := fmt.Sprintf("file:%s?mode=ro&_pragma=busy_timeout(3000)", dbPath)
	db, err := sql.Open("sqlite", dsn)
	if err != nil {
		return ""
	}
	defer func() {
		_ = db.Close()
	}()

	var urisJSON string
	err = db.QueryRowContext(ctx, `
		SELECT COALESCE(workspace_uris, '')
		FROM conversation_summaries
		WHERE conversation_id = ?
		LIMIT 1`, convID).Scan(&urisJSON)
	if err != nil {
		return ""
	}
	return parseAntigravityWorkspaceURI(urisJSON)
}

// Find locates convID's transcript.jsonl under root.
func (p AntigravityParser) Find(ctx context.Context, root, convID string) (Handle, error) {
	tpath, err := antigravityTranscriptPath(root, convID)
	if err != nil {
		return Handle{}, err
	}
	info, err := os.Stat(tpath)
	if err != nil || info.IsDir() {
		return Handle{}, ErrNotFound
	}
	cwd := queryAntigravityWorkspaceURI(ctx, root, convID)
	return Handle{
		Provider:       p.Provider(),
		ConversationID: convID,
		Path:           tpath,
		Cwd:            cwd,
		Resumable:      true,
	}, nil
}

func loadAntigravityMessagesCached(path string) ([]*sidekickv1.Message, error) {
	msgs, _, err := loadOrParseTranscript("antigravity", path, func() ([]*sidekickv1.Message, []string, error) {
		parsed, _, _, _, err := parseAntigravityTranscript(path)
		if err != nil {
			return nil, nil, err
		}
		return parsed, nil, nil
	})
	return msgs, err
}

// Messages returns normalized messages after afterSeq.
func (AntigravityParser) Messages(_ context.Context, h Handle, afterSeq, beforeSeq uint64, limit uint32) ([]*sidekickv1.Message, bool, error) {
	msgs, err := loadAntigravityMessagesCached(h.Path)
	if err != nil {
		return nil, false, err
	}
	paged, more := paginateMessagesBefore(msgs, afterSeq, beforeSeq, limit)
	return paged, more, nil
}

// Watch watches Antigravity transcript.jsonl for live step appends or compaction resets.
func (AntigravityParser) Watch(ctx context.Context, h Handle) (<-chan Event, error) {
	return watchJSONLFile(ctx, h.Path, func() ([]*sidekickv1.Message, error) {
		return loadAntigravityMessagesCached(h.Path)
	})
}
