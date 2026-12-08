package history

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

type antigravityIncrementalState struct {
	records   []antigravityLine
	posByStep map[int]int
	msgs      []*sidekickv1.Message
	title     string
	createdMs int64
	updatedMs int64
	dirty     bool
	path      string
}

func (s *antigravityIncrementalState) PrepareAppend() {}

func (s *antigravityIncrementalState) Consume(line []byte) error {
	var raw antigravityLine
	if err := json.Unmarshal(line, &raw); err != nil {
		return nil
	}
	if raw.StepIndex != nil {
		idx := *raw.StepIndex
		if pos, ok := s.posByStep[idx]; ok {
			s.records[pos] = raw
			s.dirty = true
			return nil
		}
		s.posByStep[idx] = len(s.records)
	}
	s.records = append(s.records, raw)
	s.dirty = true
	return nil
}

func (s *antigravityIncrementalState) Snapshot() ([]*sidekickv1.Message, []string) {
	if !s.dirty {
		return s.msgs, nil
	}
	s.msgs = nil
	s.title = ""
	s.createdMs = 0
	s.updatedMs = 0
	var seq uint64
	var unpairedCallIDs []string
	pendingCallByID := make(map[string]*sidekickv1.ToolCallPart)
	finalizePending := func() {
		for id, tc := range pendingCallByID {
			if tc != nil && (tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING || tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING) {
				tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			}
			delete(pendingCallByID, id)
		}
		unpairedCallIDs = unpairedCallIDs[:0]
	}
	for recIdx, raw := range s.records {
		ts := parseAntigravityTime(raw.CreatedAt)
		if ts > 0 {
			if s.createdMs == 0 {
				s.createdMs = ts
			}
			if ts > s.updatedMs {
				s.updatedMs = ts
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
			if s.title == "" {
				s.title = Preview(txt)
			}
			seq++
			s.msgs = append(s.msgs, &sidekickv1.Message{
				Seq: seq, Id: msgID, Role: sidekickv1.Role_ROLE_USER,
				Parts:         []*sidekickv1.Part{{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}}},
				CreatedUnixMs: ts,
			})
		case raw.Type == "PLANNER_RESPONSE" || (raw.Source == "MODEL" && (raw.Thinking != "" || len(raw.ToolCalls) > 0)):
			finalizePending()
			var parts []*sidekickv1.Part
			if thinking := strings.TrimSpace(raw.Thinking); thinking != "" {
				parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Thinking{Thinking: &sidekickv1.ThinkingPart{Text: thinking}}})
			}
			if txt := strings.TrimSpace(raw.Content); txt != "" {
				parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: txt}}})
			}
			for i, tc := range raw.ToolCalls {
				callID := fmt.Sprintf("%s-tc-%d", msgID, i)
				unpairedCallIDs = append(unpairedCallIDs, callID)
				tcPart := &sidekickv1.ToolCallPart{
					CallId: callID, Name: tc.Name, InputJson: jsonString(tc.Args),
					Status: sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING,
				}
				pendingCallByID[callID] = tcPart
				parts = append(parts, &sidekickv1.Part{Kind: &sidekickv1.Part_ToolCall{ToolCall: tcPart}})
			}
			if len(parts) == 0 {
				continue
			}
			seq++
			s.msgs = append(s.msgs, &sidekickv1.Message{
				Seq: seq, Id: msgID, Role: sidekickv1.Role_ROLE_ASSISTANT,
				Parts: parts, CreatedUnixMs: ts, Model: raw.Model,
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
					out += "\n" + errText
				}
			}
			if out == "" {
				continue
			}
			out, trunc := TruncateOutput(out)
			seq++
			s.msgs = append(s.msgs, &sidekickv1.Message{
				Seq: seq, Id: msgID, Role: sidekickv1.Role_ROLE_TOOL,
				Parts: []*sidekickv1.Part{{Kind: &sidekickv1.Part_ToolResult{ToolResult: &sidekickv1.ToolResultPart{
					CallId: callID, Output: out, IsError: isErr, Truncated: trunc,
				}}}},
				CreatedUnixMs: ts,
			})
		case raw.Type == "SYSTEM_MESSAGE":
			if len(unpairedCallIDs) == 0 && len(pendingCallByID) > 0 {
				finalizePending()
			}
		}
	}
	if s.updatedMs == 0 {
		if info, err := os.Stat(s.path); err == nil {
			s.updatedMs = info.ModTime().UnixMilli()
		}
	}
	s.dirty = false
	return s.msgs, nil
}
