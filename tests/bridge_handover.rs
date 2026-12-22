//! 会话交接：参数校验、源会话解析与目标选择。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, HandoverSessionRequest};
use sidekick_core::local_rpc::TerminalBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    service: BridgeService,
    sid: String,
    base: std::path::PathBuf,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-handover-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let cwd = dir.to_string_lossy().into_owned();
    let sid = sidekick_core::sid::generate_sid(
        "codex",
        &cwd,
        &std::env::var("HOME").unwrap_or_default(),
        &cwd,
        Some("12345678"),
    )
    .map_err(|error| format!("sid: {error}"))?;
    sidekick_core::state::save(
        &state_dir,
        &sidekick_core::state::Record {
            key: sid.clone(),
            tool: "codex".to_owned(),
            cwd,
            instance_id: "12345678".to_owned(),
            ..Default::default()
        },
    )?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned(), "claude".to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config).map_err(|error| format!("config: {error}"))?;
    Ok(Fixture { service, sid, base })
}

fn request(source: &str, target_tool: &str) -> HandoverSessionRequest {
    HandoverSessionRequest {
        source_session_id: source.to_owned(),
        target_tool: target_tool.to_owned(),
        target_session_id: String::new(),
        cwd: String::new(),
        handover_note: "继续这个任务".to_owned(),
        include_context: false,
    }
}

#[test]
fn handover_validates_arguments_and_sources() -> TResult {
    let fixture = fixture()?;
    // 空源。
    match fixture.service.handover_session(&request("", "claude")) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("空源不应成功: {response:?}").into()),
    }
    // 缺目标。
    match fixture.service.handover_session(&request(&fixture.sid, "")) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("缺目标不应成功: {response:?}").into()),
    }
    // 未知源。
    match fixture
        .service
        .handover_session(&request("ghost", "claude"))
    {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("未知源不应成功: {response:?}").into()),
    }
    // 目标等于源。
    let mut same = request(&fixture.sid, "");
    same.target_session_id = fixture.sid.clone();
    match fixture.service.handover_session(&same) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("同源目标不应成功: {response:?}").into()),
    }
    // 目标会话不存在。
    let mut missing = request(&fixture.sid, "");
    missing.target_session_id = "missing-session".to_owned();
    match fixture.service.handover_session(&missing) {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("未知目标不应成功: {response:?}").into()),
    }
    // 备注超长。
    let mut oversized = request(&fixture.sid, "claude");
    oversized.handover_note = "x".repeat(32 * 1024 + 1);
    match fixture.service.handover_session(&oversized) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("超长备注不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn handover_rejects_disabled_target_tool() -> TResult {
    let fixture = fixture()?;
    match fixture
        .service
        .handover_session(&request(&fixture.sid, "devin"))
    {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("未启用工具不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn empty_handover_is_rejected_before_starting_a_target() -> TResult {
    let fixture = fixture()?;
    // 即使选择未启用的工具，也应先发现无内容，不能先启动一个空会话。
    let mut empty = request(&fixture.sid, "devin");
    empty.handover_note.clear();
    empty.include_context = false;
    match fixture.service.handover_session(&empty) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(_) => return Err("空交接不能创建新会话".into()),
    }
    std::fs::remove_dir_all(&fixture.base)?;
    Ok(())
}

#[test]
fn recent_context_keeps_newest_text_within_budget() {
    use sidekick_core::bridge::handover::{
        MAX_HANDOVER_CONTEXT_BYTES, collect_context_from_messages,
    };
    use sidekick_core::frames::{Message, Part, Role, TextPart};
    let mut messages: Vec<_> = (0..6)
        .map(|i| Message {
            role: Role::User,
            parts: vec![Part::Text(TextPart {
                text: format!("turn-{i} {}", "进度".repeat(150)),
            })],
            ..Default::default()
        })
        .collect();
    messages.extend(vec![Message::default(); 6]);
    let context = collect_context_from_messages(&messages);
    assert!(
        context.contains("turn-5"),
        "末尾无正文的事件不应挤掉最新消息"
    );
    assert!(context.len() <= MAX_HANDOVER_CONTEXT_BYTES);
}
