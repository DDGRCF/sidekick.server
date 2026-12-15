//! 三个小模块：偏好 RPC、会话归属解析与 RPC 控制帧映射。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::agent_defaults::AgentDefaultStore;
use sidekick_core::bridge::agent_defaults_rpc::{
    clear_agent_default, get_agent_default, set_agent_default, validate_agent_default_tool,
};
use sidekick_core::bridge::leases::{find_mux_conversation_owner, rpc_owner};
use sidekick_core::bridge::rpc_socket::{
    ControlEvent, activity_name, control_event_frame, message_anchor, role_name, rpc_anchor,
    tool_output, tool_status_name,
};
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{
    Backend, ClearAgentDefaultRequest, Conversation as FrameConversation, ErrorCode, Message, Part,
    Role, Session, SessionActivity, SetAgentDefaultRequest, SystemEventPart, TextPart,
    ToolCallPart, ToolCallStatus, ToolResultPart,
};
use sidekick_core::mux::Session as MuxSession;
use sidekick_core::state::Conversation as StateConversation;
use sidekick_core::state::Record;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_state_dir() -> std::path::PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("sidekick-small-modules-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn config_with_tools(tools: &[&str]) -> BridgeConfig {
    BridgeConfig {
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        ..Default::default()
    }
}

#[test]
fn agent_default_rpc_roundtrip() -> TResult {
    let config = config_with_tools(&["codex", "claude", "antigravity"]);
    let dir = temp_state_dir();
    let mut store = AgentDefaultStore::new(&dir).map_err(|e| e.to_string())?;

    // 工具校验：别名归一化后查名单。
    assert_eq!(
        validate_agent_default_tool(&config, " Agy ")
            .ok()
            .as_deref(),
        Some("antigravity")
    );
    let rejected = validate_agent_default_tool(&config, "devin");
    assert!(matches!(rejected, Err(error) if error.code == ErrorCode::Forbidden));
    let rejected = validate_agent_default_tool(&config, "  ");
    assert!(rejected.is_err());

    // 未保存过时返回仅带工具名的空默认。
    let response = get_agent_default(&config, &store, "codex").map_err(|e| e.to_string())?;
    let default = response.default.ok_or("应有默认")?;
    assert_eq!(default.tool, "codex");
    assert!(default.model.is_empty());
    assert!(default.thinking_level.is_empty());

    // 设置后读到模型与思考级别（去空白）。
    let saved = set_agent_default(
        &config,
        &mut store,
        Some(&SetAgentDefaultRequest {
            tool: "codex".to_owned(),
            model: " gpt-6 ".to_owned(),
            thinking_level: " high ".to_owned(),
        }),
    )
    .map_err(|e| e.to_string())?;
    let default = saved.default.ok_or("应有默认")?;
    assert_eq!(default.model, "gpt-6");
    assert_eq!(default.thinking_level, "high");
    let fetched = get_agent_default(&config, &store, "codex").map_err(|e| e.to_string())?;
    assert_eq!(fetched.default.ok_or("应有默认")?.model.as_str(), "gpt-6");

    // 错误分支：缺请求、空模型、未放行工具。
    let missing = set_agent_default(&config, &mut store, None);
    assert!(matches!(missing, Err(error) if error.code == ErrorCode::InvalidArgument));
    let blank_model = set_agent_default(
        &config,
        &mut store,
        Some(&SetAgentDefaultRequest {
            tool: "codex".to_owned(),
            model: "  ".to_owned(),
            thinking_level: String::new(),
        }),
    );
    assert!(matches!(blank_model, Err(error) if error.code == ErrorCode::InvalidArgument));
    let forbidden = set_agent_default(
        &config,
        &mut store,
        Some(&SetAgentDefaultRequest {
            tool: "devin".to_owned(),
            model: "m".to_owned(),
            thinking_level: String::new(),
        }),
    );
    assert!(matches!(forbidden, Err(error) if error.code == ErrorCode::Forbidden));

    // 清除后回到空默认。
    let cleared = clear_agent_default(
        &config,
        &mut store,
        Some(&ClearAgentDefaultRequest {
            tool: "codex".to_owned(),
        }),
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(cleared.default.ok_or("应有默认")?.tool, "codex");
    let fetched = get_agent_default(&config, &store, "codex").map_err(|e| e.to_string())?;
    assert!(fetched.default.ok_or("应有默认")?.model.is_empty());
    assert!(clear_agent_default(&config, &mut store, None).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn state_record(key: &str, tool: &str, conv: &str) -> Record {
    Record {
        key: key.to_owned(),
        tool: tool.to_owned(),
        cwd: "/work/proj".to_owned(),
        instance_id: String::new(),
        title: "标题".to_owned(),
        conversation: Some(StateConversation {
            id: conv.to_owned(),
            provider: tool.to_owned(),
            resumable: true,
            data: Default::default(),
        }),
        forked_from: None,
        runtime_pid: 0,
        mod_time: None,
    }
}

fn mux_session(id: &str, tool: &str, backend: Backend) -> MuxSession {
    MuxSession {
        id: id.to_owned(),
        tool: tool.to_owned(),
        cwd: "/mux/cwd".to_owned(),
        instance_id: "inst1".to_owned(),
        attached_locally: true,
        attached_count: 1,
        last_activity_unix_ms: 1_700_000_000_000,
        windows: 1,
        pane_id: "%1".to_owned(),
        pane_pid: 42,
        dead: false,
        backend,
    }
}

#[test]
fn mux_owner_resolution() -> TResult {
    let records = vec![state_record("sid-a", "codex", "conv-1")];
    let sessions = vec![mux_session("sid-a", "codex", Backend::Tmux)];

    // 正常命中：会话字段来自 mux，cwd/标题来自状态记录。
    let owner =
        find_mux_conversation_owner("Codex", "conv-1", &records, &sessions).ok_or("应命中")?;
    assert_eq!(owner.backend, Backend::Tmux);
    assert_eq!(owner.session.id, "sid-a");
    assert_eq!(owner.session.cwd, "/work/proj");
    assert_eq!(owner.session.title, "标题");
    assert!(owner.session.live);
    assert!(owner.session.attached_locally);
    let conversation = owner.session.conversation.ok_or("应有会话")?;
    assert_eq!(conversation.id, "conv-1");
    assert_eq!(conversation.provider, "codex");
    assert!(conversation.resumable);

    // 死 pane 跳过。
    let mut dead = mux_session("sid-a", "codex", Backend::Tmux);
    dead.dead = true;
    assert!(find_mux_conversation_owner("codex", "conv-1", &records, &[dead]).is_none());

    // 会话 id 不匹配 / 空 conv / 空记录 / 工具不匹配。
    let other = vec![mux_session("sid-b", "codex", Backend::Tmux)];
    assert!(find_mux_conversation_owner("codex", "conv-1", &records, &other).is_none());
    assert!(find_mux_conversation_owner("codex", "", &records, &sessions).is_none());
    assert!(find_mux_conversation_owner("codex", "conv-1", &[], &sessions).is_none());
    assert!(find_mux_conversation_owner("claude", "conv-1", &records, &sessions).is_none());

    // 无会话记录（conversation=None）不参与匹配。
    let mut bare = state_record("sid-c", "codex", "conv-2");
    bare.conversation = None;
    let sessions = vec![mux_session("sid-c", "codex", Backend::Zellij)];
    assert!(find_mux_conversation_owner("codex", "conv-2", &[bare], &sessions).is_none());

    // 工具为空时不过滤。
    let owner = find_mux_conversation_owner("", "conv-1", &records, &sessions_original())
        .ok_or("应命中")?;
    assert_eq!(owner.session.id, "sid-a");

    // RPC 归属者直接标记 RPC 后端。
    let proto = Session {
        id: "rpc-1".to_owned(),
        tool: "codex".to_owned(),
        conversation: Some(Box::new(FrameConversation {
            id: "conv-1".to_owned(),
            provider: "codex".to_owned(),
            resumable: true,
        })),
        ..Default::default()
    };
    let owner = rpc_owner(proto);
    assert_eq!(owner.backend, Backend::Rpc);
    assert_eq!(owner.session.id, "rpc-1");
    Ok(())
}

fn sessions_original() -> Vec<MuxSession> {
    vec![mux_session("sid-a", "codex", Backend::Tmux)]
}

#[test]
fn anchors_detect_rewrites() -> TResult {
    let message = Message {
        seq: 7,
        id: "m1".to_owned(),
        role: Role::Assistant,
        parts: vec![Part::Text(TextPart {
            text: "hello".to_owned(),
        })],
        ..Default::default()
    };
    let anchor = message_anchor(&message);
    assert_eq!(anchor.len(), 24);
    assert!(anchor.chars().all(|ch| ch.is_ascii_hexdigit()));
    // 相同内容相同锚点；改动任意字节锚点变化。
    assert_eq!(message_anchor(&message), anchor);
    let mut changed = message.clone();
    changed.parts = vec![Part::Text(TextPart {
        text: "hellp".to_owned(),
    })];
    assert_ne!(message_anchor(&changed), anchor);

    // 锚点匹配。
    let found = rpc_anchor(std::slice::from_ref(&message), 7, &anchor).ok_or("应命中")?;
    assert_eq!(found.seq, 7);
    // 空锚点只校验 seq。
    assert!(rpc_anchor(std::slice::from_ref(&message), 7, "").is_some());
    // seq 不符、锚点不符、after=0、条数不对。
    assert!(rpc_anchor(std::slice::from_ref(&message), 8, &anchor).is_none());
    assert!(rpc_anchor(std::slice::from_ref(&message), 7, "deadbeef").is_none());
    assert!(rpc_anchor(std::slice::from_ref(&message), 0, &anchor).is_none());
    assert!(rpc_anchor(&[], 7, &anchor).is_none());
    let two = vec![message.clone(), message.clone()];
    assert!(rpc_anchor(&two, 7, &anchor).is_none());
    Ok(())
}

#[test]
fn tool_output_truncation() {
    let result = ToolResultPart {
        call_id: "c1".to_owned(),
        output: "done".to_owned(),
        is_error: false,
        truncated: false,
    };
    assert_eq!(tool_output(&result, 320), "Completed · done");
    let failed = ToolResultPart {
        is_error: true,
        ..result.clone()
    };
    assert_eq!(tool_output(&failed, 320), "Failed · done");
    let truncated = ToolResultPart {
        output: "abcdefghij".to_owned(),
        truncated: true,
        ..result.clone()
    };
    assert_eq!(tool_output(&truncated, 4), "Completed · abcd… [truncated]");
    // 多字节字符不切坏：中文每字 3 字节，上限 4 只能保留 1 个字。
    let chinese = ToolResultPart {
        output: "一二三".to_owned(),
        ..result.clone()
    };
    assert_eq!(tool_output(&chinese, 4), "Completed · 一…");
    // 上限 0：输出全部截掉，只剩省略号（与基线一致）。
    assert_eq!(tool_output(&result, 0), "Completed · …");
}

#[test]
fn control_event_frames() {
    assert_eq!(role_name(Role::User), "USER");
    assert_eq!(tool_status_name(ToolCallStatus::Running), "running");
    assert_eq!(
        activity_name(SessionActivity::WaitingInput),
        "WAITING_INPUT"
    );

    let reset = control_event_frame(&ControlEvent::Reset).ok_or("应有帧");
    assert!(reset.is_ok());
    let Ok(reset) = reset else { return };
    assert_eq!(reset["ok"], true);
    assert_eq!(reset["reset"], true);

    // 消息：文本 + 工具调用 + 工具结果 + 系统事件 + 媒体。
    let message = Message {
        seq: 3,
        role: Role::Assistant,
        parts: vec![
            Part::Text(TextPart {
                text: "第一段".to_owned(),
            }),
            Part::ToolCall(ToolCallPart {
                name: "read".to_owned(),
                status: ToolCallStatus::Completed,
                ..Default::default()
            }),
            Part::ToolResult(ToolResultPart {
                call_id: "c1".to_owned(),
                output: "内容".to_owned(),
                is_error: false,
                truncated: false,
            }),
            Part::SystemEvent(SystemEventPart {
                title: "系统".to_owned(),
                ..Default::default()
            }),
            Part::Media(sidekick_core::frames::MediaPart::default()),
        ],
        ..Default::default()
    };
    let frame =
        control_event_frame(&ControlEvent::Message(Box::new(message.clone()))).ok_or("应有帧");
    let Ok(frame) = frame else { return };
    assert_eq!(frame["ok"], true);
    assert_eq!(frame["seq"], 3);
    assert_eq!(frame["role"], "ASSISTANT");
    assert_eq!(frame["result"], true);
    assert_eq!(frame["anchor"], message_anchor(&message));
    assert_eq!(
        frame["text"],
        "第一段\n› read · completed\nCompleted · 内容\n系统\n[Attachment]"
    );

    let draft = control_event_frame(&ControlEvent::Draft {
        active: true,
        text: "草".to_owned(),
        status: "生成中".to_owned(),
    });
    let Ok(draft) = draft.ok_or("应有帧") else {
        return;
    };
    assert_eq!(draft["draft"], true);
    assert_eq!(draft["text"], "草");
    assert_eq!(draft["status"], "生成中");

    let request = control_event_frame(&ControlEvent::Request {
        title: "审批".to_owned(),
        resolved: false,
    });
    let Ok(request) = request.ok_or("应有帧") else {
        return;
    };
    assert_eq!(request["request"], "审批");
    assert_eq!(request["resolved"], false);

    let session = Session {
        id: "s1".to_owned(),
        tool: "codex".to_owned(),
        live: true,
        activity: SessionActivity::Working,
        status_text: "思考中…".to_owned(),
        ..Default::default()
    };
    let updated = control_event_frame(&ControlEvent::Updated(Box::new(session)));
    let Ok(updated) = updated.ok_or("应有帧") else {
        return;
    };
    assert_eq!(updated["session"]["id"], "s1");
    assert_eq!(updated["session"]["activity"], "WORKING");
    assert_eq!(updated["session"]["live"], true);

    let config = control_event_frame(&ControlEvent::Config { running: true });
    let Ok(config) = config.ok_or("应有帧") else {
        return;
    };
    assert_eq!(config["running"], true);
}
