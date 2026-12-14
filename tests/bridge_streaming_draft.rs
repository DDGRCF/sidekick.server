//! 结构化草稿状态机：斜杠命令、重复抑制、已提交等价抑制与轮次收尾。
#![forbid(unsafe_code)]

use sidekick_core::bridge::streaming_draft::{
    LiveStreamState, dialog_proto_digest, extract_message_plain_text,
    has_interactive_question_tool_call, has_non_question_tool_call, is_interactive_slash_command,
    message_proto_digest,
};
use sidekick_core::frames::{
    InteractiveDialog, Message, Part, Role, StreamingDraft, TextPart, ToolCallPart,
};

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

fn tool_part(name: &str) -> Part {
    Part::ToolCall(ToolCallPart {
        call_id: "c1".to_owned(),
        name: name.to_owned(),
        ..Default::default()
    })
}

fn assistant(model: &str, parts: Vec<Part>) -> Message {
    Message {
        role: Role::Assistant,
        model: model.to_owned(),
        parts,
        ..Default::default()
    }
}

#[test]
fn slash_command_classification() {
    for command in [
        "/model",
        "/thinking",
        "/settings",
        "/btw",
        "/status",
        "/quit gpt",
    ] {
        assert!(is_interactive_slash_command(command), "{command}");
    }
    assert!(is_interactive_slash_command("  /cost "));
    for text in ["/unknowncmd", "普通消息 /model", "", "  "] {
        assert!(!is_interactive_slash_command(text), "{text}");
    }
}

#[test]
fn plain_text_and_tool_detection() {
    let message = assistant(
        "m",
        vec![
            text_part("  第一段 "),
            text_part(""),
            tool_part("ask_user_question"),
        ],
    );
    assert_eq!(extract_message_plain_text(&message), "第一段");
    assert!(has_interactive_question_tool_call(&message));
    assert!(!has_non_question_tool_call(&message));

    let with_tool = assistant("m", vec![text_part("改好了"), tool_part("read")]);
    assert!(!has_interactive_question_tool_call(&with_tool));
    assert!(has_non_question_tool_call(&with_tool));
}

#[test]
fn digests_are_stable_and_distinguish_content() {
    let first = assistant("m", vec![text_part("a")]);
    let second = assistant("m", vec![text_part("b")]);
    assert_eq!(message_proto_digest(&first), message_proto_digest(&first));
    assert_ne!(message_proto_digest(&first), message_proto_digest(&second));

    let dialog = InteractiveDialog {
        open: true,
        kind: "model".to_owned(),
        ..Default::default()
    };
    let other = InteractiveDialog {
        open: true,
        kind: "thinking".to_owned(),
        ..Default::default()
    };
    assert_eq!(dialog_proto_digest(&dialog), dialog_proto_digest(&dialog));
    assert_ne!(dialog_proto_digest(&dialog), dialog_proto_digest(&other));
}

#[test]
fn begin_prompt_emits_thinking_once() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = LiveStreamState::new(true);
    let Some(draft) = state.begin_prompt("帮我改代码", "codex") else {
        return Err("应广播草稿".into());
    };
    assert!(draft.active);
    assert_eq!(draft.status, "思考中…");
    assert_eq!(draft.model, "codex");
    // 第二次内容相同：不再广播。
    assert!(state.begin_prompt("再说一次", "codex").is_none());
    Ok(())
}

#[test]
fn begin_prompt_skips_slash_commands_and_unsubscribed() {
    let mut state = LiveStreamState::new(true);
    assert!(state.begin_prompt("/model gpt", "codex").is_none());
    assert!(state.want_draft());

    let mut quiet = LiveStreamState::new(false);
    assert!(quiet.begin_prompt("普通提问", "codex").is_none());
    assert!(
        quiet
            .on_agent_draft(&StreamingDraft {
                active: true,
                text: "x".to_owned(),
                ..Default::default()
            })
            .is_none()
    );
}

#[test]
fn agent_draft_dedupes_and_echoes_model() -> Result<(), Box<dyn std::error::Error>> {
    let mut state = LiveStreamState::new(true);
    let draft = StreamingDraft {
        active: true,
        text: "部分".to_owned(),
        thinking: "想想".to_owned(),
        model: "claude-opus-5-5".to_owned(),
        ..Default::default()
    };
    let Some(out) = state.on_agent_draft(&draft) else {
        return Err("应广播".into());
    };
    assert_eq!(out.text, "部分");
    assert_eq!(out.thinking, "想想");
    assert_eq!(out.model, "claude-opus-5-5");
    assert_eq!(state.active_model(), "claude-opus-5-5");
    // 完全相同的草稿再次到达：抑制。
    assert!(state.on_agent_draft(&draft).is_none());

    // 非活动草稿归一化为空快照。
    let Some(idle) = state.on_agent_draft(&StreamingDraft {
        active: false,
        text: "残留".to_owned(),
        ..Default::default()
    }) else {
        return Err("应广播收尾".into());
    };
    assert!(!idle.active);
    assert_eq!(idle.text, "");
    Ok(())
}

#[test]
fn agent_draft_equivalent_to_committed_reply_is_suppressed() {
    let mut state = LiveStreamState::new(true);
    // 先提交一条助手回复（此时没有活动草稿，因此不会广播收尾）。
    let committed = assistant("m", vec![text_part("改  好了")]);
    assert!(state.on_committed_message(&committed).is_none());
    // 随后到达的等价草稿（空白差异）必须被抑制。
    let echo = state.on_agent_draft(&StreamingDraft {
        active: true,
        text: "改 好了".to_owned(),
        ..Default::default()
    });
    assert!(echo.is_none(), "等价草稿应被抑制");
}

#[test]
fn committed_message_ends_draft_only_when_turn_concludes() -> Result<(), Box<dyn std::error::Error>>
{
    let mut state = LiveStreamState::new(true);
    let _ = state.begin_prompt("干活", "codex");

    // 带工具调用的中间消息：不关草稿。
    let intermediate = assistant("codex", vec![text_part("先读文件"), tool_part("read")]);
    assert!(state.on_committed_message(&intermediate).is_none());

    // 最终正文（无待处理工具）：广播关闭草稿。
    let final_message = assistant("codex", vec![text_part("改好了")]);
    let Some(closing) = state.on_committed_message(&final_message) else {
        return Err("应关闭草稿".into());
    };
    assert!(!closing.active);
    assert_eq!(closing.model, "codex");

    // 已经关闭后重复提交：不再广播。
    assert!(state.on_committed_message(&final_message).is_none());

    // 交互提问（等待用户输入）也算轮次结束。
    let _ = state.begin_prompt("再问一次", "codex");
    let question = assistant("codex", vec![tool_part("ask_user_question")]);
    let Some(closing) = state.on_committed_message(&question) else {
        return Err("提问应关闭草稿".into());
    };
    assert!(!closing.active);
    Ok(())
}

#[test]
fn user_message_resets_committed_tail() {
    let mut state = LiveStreamState::new(true);
    let _ = state.on_committed_message(&assistant("m", vec![text_part("旧回复")]));
    let user = Message {
        role: Role::User,
        parts: vec![text_part("新问题")],
        ..Default::default()
    };
    assert!(state.on_committed_message(&user).is_none());
    // 已提交尾部被清空，等价的草稿不再被抑制。
    let echo = state.on_agent_draft(&StreamingDraft {
        active: true,
        text: "旧回复".to_owned(),
        ..Default::default()
    });
    assert!(echo.is_some(), "清空后同样文本应重新广播");
}
