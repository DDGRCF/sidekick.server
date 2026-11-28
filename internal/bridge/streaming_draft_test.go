package bridge

import (
	"testing"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

func TestLiveStreamStateTracksStructuredAgentDraftsAndSkipsSlashCommands(t *testing.T) {
	st := &liveStreamState{wantDraft: true, tool: "pi"}

	// Interactive UI slash commands like /model must NOT create a stuck thinking draft.
	if emit, d := st.beginPrompt("/model", "pi"); emit || d != nil {
		t.Fatalf("expected /model slash command to skip active draft, got emit=%v d=%+v", emit, d)
	}

	// Submitting a real prompt emits one calm active thinking draft with empty text.
	emit, d := st.beginPrompt("你好", "pi")
	if !emit || d == nil || !d.Active || d.Text != "" || d.Model != "pi" {
		t.Fatalf("unexpected beginPrompt state: emit=%v d=%+v", emit, d)
	}
	// Duplicate empty active draft with same status is suppressed.
	if emit, _ = st.onAgentDraft(&sidekickv1.StreamingDraft{Active: true, Status: "思考中…", Model: "deepseek/deepseek-v4.1-flash"}); emit {
		t.Fatal("expected identical empty draft to be suppressed")
	}

	// Live thinking_delta streams cleanly before prose starts.
	emit, d = st.onAgentDraft(&sidekickv1.StreamingDraft{
		Active:   true,
		Thinking: "先分析需求",
		Status:   "思考中…",
		Model:    "deepseek/deepseek-v4.1-flash",
	})
	if !emit || d == nil || d.Thinking != "先分析需求" || d.Text != "" {
		t.Fatalf("unexpected live thinking draft: emit=%v d=%+v", emit, d)
	}

	// Token-by-token native structured text deltas emit cleanly.
	emit, d = st.onAgentDraft(&sidekickv1.StreamingDraft{
		Active: true,
		Text:   "你好，",
		Status: "正在生成回复…",
		Model:  "deepseek/deepseek-v4.1-flash",
	})
	if !emit || d == nil || !d.Active || d.Text != "你好，" || d.Model != "deepseek/deepseek-v4.1-flash" {
		t.Fatalf("unexpected delta 1: emit=%v d=%+v", emit, d)
	}
	emit, d = st.onAgentDraft(&sidekickv1.StreamingDraft{
		Active: true,
		Text:   "你好，这是纯结构化流式正文。",
		Status: "正在生成回复…",
	})
	if !emit || d == nil || d.Text != "你好，这是纯结构化流式正文。" {
		t.Fatalf("unexpected delta 2: emit=%v d=%+v", emit, d)
	}
	// Identical delta is deduplicated.
	if emit, _ = st.onAgentDraft(&sidekickv1.StreamingDraft{Active: true, Text: "你好，这是纯结构化流式正文。", Status: "正在生成回复…"}); emit {
		t.Fatal("expected identical draft to be deduplicated")
	}

	// Authoritative structured assistant commit clears draft cleanly.
	emit, d = st.onCommittedMessage(&sidekickv1.Message{
		Seq:   2,
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Model: "deepseek/deepseek-v4.1-flash",
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "你好，这是纯结构化流式正文。"}},
		}},
	})
	if !emit || d == nil || d.Active || d.Text != "" || d.Model != "deepseek/deepseek-v4.1-flash" {
		t.Fatalf("expected draft cleared on commit, got emit=%v d=%+v", emit, d)
	}

	// Late stale draft matching committed text is suppressed.
	if emit, _ = st.onAgentDraft(&sidekickv1.StreamingDraft{Active: true, Text: "你好，这是纯结构化流式正文。"}); emit {
		t.Fatal("expected committed duplicate draft to be suppressed")
	}
}

func TestLiveStreamStateClearsOnInteractiveQuestionCommit(t *testing.T) {
	st := &liveStreamState{wantDraft: true, tool: "pi"}
	st.beginPrompt("女孩", "pi")

	emit, d := st.onCommittedMessage(&sidekickv1.Message{
		Seq:   2,
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Model: "deepseek/deepseek-v4.1-flash",
		Parts: []*sidekickv1.Part{{
			Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
				CallId:    "q1",
				Name:      "ask_user_question",
				InputJson: `{"questions":[]}`,
			}},
		}},
	})
	if !emit || d == nil || d.Active || d.Text != "" {
		t.Fatalf("expected interactive question commit to clear active draft, got emit=%v d=%+v", emit, d)
	}
}

func TestLiveStreamStateStaysActiveAcrossIntermediateToolStep(t *testing.T) {
	st := &liveStreamState{wantDraft: true, tool: "pi"}
	st.beginPrompt("检查并修复测试", "pi")

	// Step 1 commits brief narration + a non-question tool call: turn is still executing,
	// so liveStreamState must NOT clear the active draft prematurely.
	emit, d := st.onCommittedMessage(&sidekickv1.Message{
		Seq:   2,
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Model: "deepseek/deepseek-v4.1-flash",
		Parts: []*sidekickv1.Part{
			{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "我先运行单测排查问题。"}}},
			{Kind: &sidekickv1.Part_ToolCall{ToolCall: &sidekickv1.ToolCallPart{
				CallId:    "c1",
				Name:      "bash",
				InputJson: `{"command":"go test ./..."}`,
			}}},
		},
	})
	if emit || d != nil || !st.lastDraft.active {
		t.Fatalf("expected intermediate narration + tool call to keep draft active, got emit=%v d=%+v active=%v", emit, d, st.lastDraft.active)
	}

	// Step 2 commits final prose with no tool call -> draft clears cleanly.
	emit, d = st.onCommittedMessage(&sidekickv1.Message{
		Seq:   4,
		Role:  sidekickv1.Role_ROLE_ASSISTANT,
		Model: "deepseek/deepseek-v4.1-flash",
		Parts: []*sidekickv1.Part{
			{Kind: &sidekickv1.Part_Text{Text: &sidekickv1.TextPart{Text: "所有测试已通过。"}}},
		},
	})
	if !emit || d == nil || d.Active || d.Text != "" {
		t.Fatalf("expected final answer commit to clear active draft, got emit=%v d=%+v", emit, d)
	}
}
