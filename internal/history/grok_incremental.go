package history

import (
	"encoding/json"
	"os"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

// grokIncrementalState carries parseGrokChatHistory's cross-line state so
// appended chat_history.jsonl lines can be consumed without re-parsing the
// whole file. Pending reasoning is deliberately NOT flushed by Snapshot:
// it merges into the next user/assistant/tool_result row, mirroring the
// cold parse except for a reasoning-only file tail. parseGrokChatHistory
// delegates to the same state and flushes explicitly at EOF.
type grokIncrementalState struct {
	msgs            []*sidekickv1.Message
	seq             uint64
	pendingThinking []string
	lastModel       string
	defaultTsMs     int64
	dirty           bool
}

func newGrokIncrementalState(defaultTsMs int64) incrementalParser {
	return &grokIncrementalState{defaultTsMs: defaultTsMs}
}

func grokFileMtimeMs(path string) int64 {
	if info, err := os.Stat(path); err == nil {
		return info.ModTime().UnixMilli()
	}
	return 0
}

func (s *grokIncrementalState) PrepareAppend() {
	s.msgs = cloneMessagesForAppend(s.msgs)
}

func (s *grokIncrementalState) flushOrphanThinking(ts int64, model string) {
	if len(s.pendingThinking) == 0 {
		return
	}
	joined := strings.TrimSpace(strings.Join(s.pendingThinking, "\n"))
	s.pendingThinking = nil
	if joined == "" {
		return
	}
	s.seq++
	s.msgs = append(s.msgs, &sidekickv1.Message{
		Seq:           s.seq,
		Role:          sidekickv1.Role_ROLE_ASSISTANT,
		Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: joined}}}},
		CreatedUnixMs: ts,
		Model:         model,
	})
}

func (s *grokIncrementalState) Consume(line []byte) error {
	var row grokChatRow
	if err := json.Unmarshal(line, &row); err != nil {
		return nil
	}
	s.consumeRow(row)
	return nil
}

func (s *grokIncrementalState) consumeRow(row grokChatRow) {
	s.dirty = true
	ts := ParseTimestamp(row.Timestamp)
	if ts == 0 {
		ts = ParseTimestamp(row.CreatedAt)
	}
	if ts == 0 {
		ts = s.defaultTsMs
	}

	switch row.Type {
	case "system":
		return
	case "reasoning":
		var blocks []string
		for _, sm := range row.Summary {
			if t := strings.TrimSpace(sm.Text); t != "" {
				blocks = append(blocks, t)
			}
		}
		if len(blocks) > 0 {
			s.pendingThinking = append(s.pendingThinking, strings.Join(blocks, "\n"))
		}
	case "user":
		if strings.TrimSpace(row.SyntheticReason) != "" {
			return
		}
		txt, ok := extractGrokUserPrompt(flattenGrokContent(row.Content))
		if !ok {
			return
		}
		s.flushOrphanThinking(ts, s.lastModel)
		s.seq++
		s.msgs = append(s.msgs, &sidekickv1.Message{
			Seq:           s.seq,
			Role:          sidekickv1.Role_ROLE_USER,
			Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}}},
			CreatedUnixMs: ts,
		})
	case "assistant":
		if row.ModelID != "" {
			s.lastModel = row.ModelID
		}
		var parts []*sidekickv1.Part
		if len(s.pendingThinking) > 0 {
			joined := strings.TrimSpace(strings.Join(s.pendingThinking, "\n"))
			s.pendingThinking = nil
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
			return
		}
		s.seq++
		s.msgs = append(s.msgs, &sidekickv1.Message{
			Seq:           s.seq,
			Role:          sidekickv1.Role_ROLE_ASSISTANT,
			Parts:         parts,
			CreatedUnixMs: ts,
			Model:         row.ModelID,
		})
	case "tool_result":
		s.flushOrphanThinking(ts, s.lastModel)
		rawOut := flattenGrokContent(row.Content)
		if row.ToolCallID == "" && strings.TrimSpace(rawOut) == "" {
			return
		}
		out, trunc := TruncateOutput(rawOut)
		s.seq++
		s.msgs = append(s.msgs, &sidekickv1.Message{
			Seq:  s.seq,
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

func (s *grokIncrementalState) Snapshot() ([]*sidekickv1.Message, []string) {
	if s.dirty {
		reconcileToolCallStatuses(s.msgs)
		s.dirty = false
	}
	return s.msgs, nil
}
