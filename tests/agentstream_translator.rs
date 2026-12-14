//! 翻译器：消息判定、运行中工具标签与草稿推断。
#![forbid(unsafe_code)]

use sidekick_core::agentstream::translator::{
    canonical_tool, extract_tool_draft_target, format_running_tool_status, infer_draft_details,
    message_has_interactive_question, message_has_non_question_tool_call, message_has_text,
};
use sidekick_core::frames::{Message, Part, Role, TextPart, ToolCallPart, ToolCallStatus};

fn text(body: &str) -> Part {
    Part::Text(TextPart {
        text: body.to_owned(),
    })
}

fn tool(name: &str, status: ToolCallStatus, input: &str) -> Part {
    Part::ToolCall(ToolCallPart {
        call_id: "c1".to_owned(),
        name: name.to_owned(),
        input_json: input.to_owned(),
        status,
    })
}

fn message(role: Role, parts: Vec<Part>) -> Message {
    Message {
        role,
        model: "m".to_owned(),
        parts,
        ..Default::default()
    }
}

#[test]
fn canonical_names_and_text_detection() {
    assert_eq!(canonical_tool(" AGY "), "antigravity");
    assert_eq!(canonical_tool("Codex"), "codex");
    assert!(message_has_text(&message(
        Role::Assistant,
        vec![text(" hi ")]
    )));
    assert!(!message_has_text(&message(
        Role::Assistant,
        vec![text("   ")]
    )));
    assert!(!message_has_text(&message(Role::Assistant, vec![])));
}

#[test]
fn tool_target_extraction() {
    assert_eq!(
        extract_tool_draft_target(r#"{"path":"/a/b/c.rs"}"#),
        "c.rs",
        "路径只保留 basename"
    );
    assert_eq!(
        extract_tool_draft_target(r#"{"command":"ls -la\nsecond line"}"#),
        "ls -la",
        "多行取首行"
    );
    let long = "x".repeat(40);
    let truncated = extract_tool_draft_target(&format!(r#"{{"query":"{long}"}}"#));
    assert_eq!(truncated.chars().count(), 28);
    assert!(truncated.ends_with('…'));
    // 非对象/空值/未知键。
    assert_eq!(extract_tool_draft_target("not json"), "");
    assert_eq!(extract_tool_draft_target(r#"{"path":"  "}"#), "");
    assert_eq!(extract_tool_draft_target(r#"{"other":"x"}"#), "");
    assert_eq!(extract_tool_draft_target(r#"{"path":42}"#), "");
    // `toolSummary` 优先于 `path`。
    assert_eq!(
        extract_tool_draft_target(r#"{"path":"/a/b.rs","toolSummary":"读文件"}"#),
        "读文件"
    );
}

#[test]
fn running_tool_status() {
    let running = message(
        Role::Assistant,
        vec![tool(
            "read",
            ToolCallStatus::Running,
            r#"{"path":"/x/y.rs"}"#,
        )],
    );
    assert_eq!(
        format_running_tool_status(&running),
        "正在运行 read · y.rs…"
    );
    let pending = message(
        Role::Assistant,
        vec![tool("grep", ToolCallStatus::Pending, "")],
    );
    assert_eq!(format_running_tool_status(&pending), "正在运行 grep…");
    // 空名称回退 tool；完成态不展示。
    let unnamed = message(
        Role::Assistant,
        vec![tool("  ", ToolCallStatus::Running, "{}")],
    );
    assert_eq!(format_running_tool_status(&unnamed), "正在运行 tool…");
    let done = message(
        Role::Assistant,
        vec![tool("read", ToolCallStatus::Completed, "{}")],
    );
    assert_eq!(format_running_tool_status(&done), "");
}

fn draft(message: &Message) -> Option<(bool, String, String)> {
    infer_draft_details(message, "default-model")
        .map(|draft| (draft.active, draft.status, draft.model))
}

#[test]
fn infers_drafts_from_committed_messages() {
    // 用户提问：活跃「思考中…」。
    assert_eq!(
        draft(&message(Role::User, vec![])),
        Some((true, "思考中…".to_owned(), "m".to_owned()))
    );
    // 工具消息。
    assert_eq!(
        draft(&message(Role::Tool, vec![])),
        Some((true, "思考下一步…".to_owned(), "m".to_owned()))
    );
    // 交互提问：结束（等用户输入）。
    assert_eq!(
        draft(&message(
            Role::Assistant,
            vec![tool("ask_user_question", ToolCallStatus::Running, "{}")]
        )),
        Some((false, String::new(), "m".to_owned()))
    );
    // 有运行中工具：状态标签。
    assert_eq!(
        draft(&message(
            Role::Assistant,
            vec![
                text("准备读文件"),
                tool("read", ToolCallStatus::Running, r#"{"path":"a.rs"}"#),
            ]
        )),
        Some((true, "正在运行 read · a.rs…".to_owned(), "m".to_owned()))
    );
    // 只有已完成工具：执行工具中。
    assert_eq!(
        draft(&message(
            Role::Assistant,
            vec![tool("read", ToolCallStatus::Completed, "{}")]
        )),
        Some((true, "执行工具中…".to_owned(), "m".to_owned()))
    );
    // 纯文本：结束。
    assert_eq!(
        draft(&message(Role::Assistant, vec![text("改好了")])),
        Some((false, String::new(), "m".to_owned()))
    );
    // 只有思考：仍在进行。
    let thinking_only = Message {
        role: Role::Assistant,
        model: "m".to_owned(),
        parts: vec![Part::Thinking(Default::default())],
        ..Default::default()
    };
    assert_eq!(
        draft(&thinking_only),
        Some((true, "思考中…".to_owned(), "m".to_owned()))
    );
    // 系统消息不推断。
    assert_eq!(draft(&message(Role::System, vec![])), None);

    // 默认模型回填。
    let no_model = Message {
        role: Role::User,
        ..Default::default()
    };
    assert_eq!(
        draft(&no_model),
        Some((true, "思考中…".to_owned(), "default-model".to_owned()))
    );
}

#[test]
fn question_and_tool_detection() {
    let question = message(
        Role::Assistant,
        vec![tool("ASK_USER_QUESTION", ToolCallStatus::Running, "{}")],
    );
    assert!(message_has_interactive_question(&question));
    assert!(!message_has_non_question_tool_call(&question));
    let regular = message(
        Role::Assistant,
        vec![tool("read", ToolCallStatus::Running, "{}")],
    );
    assert!(!message_has_interactive_question(&regular));
    assert!(message_has_non_question_tool_call(&regular));
    let plain = message(Role::Assistant, vec![text("hi")]);
    assert!(!message_has_interactive_question(&plain));
    assert!(!message_has_non_question_tool_call(&plain));
}
