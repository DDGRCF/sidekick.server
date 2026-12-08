package history

import (
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"google.golang.org/protobuf/proto"
)

type toolStatusRef struct {
	messageIndex int
	callID       string
}

type incrementalToolStatus struct {
	pending map[string]toolStatusRef
	order   []string
}

func (t *incrementalToolStatus) apply(msgs []*sidekickv1.Message, start int) {
	if t.pending == nil {
		t.pending = make(map[string]toolStatusRef)
	}
	mutable := func(index int) *sidekickv1.Message {
		msgs[index] = proto.Clone(msgs[index]).(*sidekickv1.Message)
		return msgs[index]
	}
	setCallStatus := func(ref toolStatusRef, status sidekickv1.ToolCallStatus) {
		if ref.messageIndex < 0 || ref.messageIndex >= len(msgs) {
			return
		}
		msg := mutable(ref.messageIndex)
		for _, part := range msg.Parts {
			if tc := part.GetToolCall(); tc != nil && tc.CallId == ref.callID {
				tc.Status = status
				return
			}
		}
	}
	finalizePending := func() {
		for _, id := range t.order {
			ref, ok := t.pending[id]
			if !ok {
				continue
			}
			setCallStatus(ref, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED)
			delete(t.pending, id)
		}
		t.order = t.order[:0]
	}
	for i := start; i < len(msgs); i++ {
		msg := msgs[i]
		if msg == nil {
			continue
		}
		var hasToolResult, hasText, hasToolCall bool
		for _, part := range msg.Parts {
			if tr := part.GetToolResult(); tr != nil {
				hasToolResult = true
				if ref, ok := t.pending[tr.CallId]; ok {
					status := sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
					if tr.IsError {
						status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
					}
					setCallStatus(ref, status)
					delete(t.pending, tr.CallId)
				}
			}
			if tp := part.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
				hasText = true
			}
			if part.GetToolCall() != nil {
				hasToolCall = true
			}
		}
		switch msg.Role {
		case sidekickv1.Role_ROLE_USER:
			if hasText && !hasToolResult {
				finalizePending()
			}
		case sidekickv1.Role_ROLE_ASSISTANT:
			if hasText && !hasToolCall {
				finalizePending()
			}
			for _, part := range msg.Parts {
				tc := part.GetToolCall()
				if tc == nil || isQuestionToolName(tc.Name) || tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED {
					continue
				}
				if tc.CallId == "" {
					continue
				}
				setCallStatus(toolStatusRef{messageIndex: i, callID: tc.CallId}, sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING)
				t.pending[tc.CallId] = toolStatusRef{messageIndex: i, callID: tc.CallId}
				t.order = append(t.order, tc.CallId)
			}
		}
	}
}
