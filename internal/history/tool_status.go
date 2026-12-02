package history

import (
	"strings"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func isQuestionToolName(name string) bool {
	switch strings.ToLower(strings.TrimSpace(name)) {
	case "ask_question", "ask_user_question", "askuserquestion":
		return true
	default:
		return false
	}
}

// reconcileToolCallStatuses pairs ToolCallPart and ToolResultPart messages in chronological order
// so in-flight tool calls remain RUNNING until their corresponding result arrives, fail accurately
// on error results, and close cleanly if the conversation moves on without a result.
func reconcileToolCallStatuses(msgs []*sidekickv1.Message) {
	pending := make(map[string]*sidekickv1.ToolCallPart)
	var pendingOrder []string

	finalizePending := func() {
		for _, id := range pendingOrder {
			if tc := pending[id]; tc != nil &&
				(tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING ||
					tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_PENDING) {
				tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
			}
			delete(pending, id)
		}
		pendingOrder = pendingOrder[:0]
	}

	for _, m := range msgs {
		if m == nil {
			continue
		}
		var hasToolResult, hasText, hasToolCall bool
		for _, p := range m.Parts {
			if tr := p.GetToolResult(); tr != nil {
				hasToolResult = true
				if tc := pending[tr.CallId]; tc != nil {
					if tr.IsError {
						tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED
					} else {
						tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_COMPLETED
					}
					delete(pending, tr.CallId)
				}
			}
			if tp := p.GetText(); tp != nil && strings.TrimSpace(tp.Text) != "" {
				hasText = true
			}
			if p.GetToolCall() != nil {
				hasToolCall = true
			}
		}

		switch m.Role {
		case sidekickv1.Role_ROLE_USER:
			if hasText && !hasToolResult {
				finalizePending()
			}
		case sidekickv1.Role_ROLE_ASSISTANT:
			if hasText && !hasToolCall {
				finalizePending()
			}
			for _, p := range m.Parts {
				tc := p.GetToolCall()
				if tc == nil || isQuestionToolName(tc.Name) {
					continue
				}
				if tc.Status == sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_FAILED {
					continue
				}
				if tc.CallId != "" {
					tc.Status = sidekickv1.ToolCallStatus_TOOL_CALL_STATUS_RUNNING
					pending[tc.CallId] = tc
					pendingOrder = append(pendingOrder, tc.CallId)
				}
			}
		}
	}
}
