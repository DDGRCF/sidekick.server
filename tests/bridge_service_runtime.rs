//! BridgeService 的运行时能力：会话配置、压缩、命令、旁白与 Agent 默认。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{
    BtwQueryRequest, ErrorCode, GetSessionConfigRequest, ListCommandsRequest,
};
use sidekick_core::local_rpc::LocalBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_state_dir() -> std::path::PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "sidekick-service-runtime-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn service() -> Result<BridgeService, Box<dyn std::error::Error>> {
    let dir = temp_state_dir();
    let config = BridgeConfig {
        tools: vec!["codex".to_owned(), "claude".to_owned()],
        state_dir: dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    BridgeService::new(config).map_err(|error| format!("config: {error}").into())
}

#[test]
fn missing_session_reports_not_found() -> TResult {
    let service = service()?;
    match service.session_config("ghost") {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(config) => return Err(format!("期望 NotFound，实际 {config:?}").into()),
    }
    match service.compact_session("ghost", "") {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(outcome) => return Err(format!("期望 NotFound，实际 {outcome:?}").into()),
    }
    let commands = service.list_commands(&ListCommandsRequest {
        session_id: "ghost".to_owned(),
        tool: "codex".to_owned(),
        cwd: "/tmp/ws".to_owned(),
    })?;
    assert!(commands.is_empty(), "无 live 会话时命令表为空");
    Ok(())
}

#[test]
fn agent_defaults_roundtrip_through_service() -> TResult {
    let service = service()?;
    let empty = service.agent_default("codex")?;
    let default = empty.default.ok_or("缺 default")?;
    assert_eq!(default.tool, "codex");
    assert!(default.model.is_empty());

    let saved = service.set_agent_default("codex", "gpt-5", "high")?;
    let saved = saved.default.ok_or("缺 default")?;
    assert_eq!(saved.model, "gpt-5");
    assert_eq!(saved.thinking_level, "high");

    let loaded = service.agent_default("codex")?;
    assert_eq!(loaded.default.ok_or("缺 default")?.model, "gpt-5");

    // 不在允许名单的工具被拒绝。
    match service.set_agent_default("devin", "x", "y") {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("期望 Forbidden，实际 {response:?}").into()),
    }

    service.clear_agent_default("codex")?;
    let cleared = service.agent_default("codex")?;
    assert!(cleared.default.ok_or("缺 default")?.model.is_empty());
    Ok(())
}

#[test]
fn btw_and_quotas_do_not_fake_results() -> TResult {
    let service = service()?;
    let base = BtwQueryRequest {
        session_id: "s1".to_owned(),
        tool: "codex".to_owned(),
        cwd: "/tmp/ws".to_owned(),
        conversation_id: "conv-1".to_owned(),
        question: String::new(),
        quote_author: String::new(),
        ..Default::default()
    };
    match service.btw_query(&base) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("空问题应拒绝，实际 {response:?}").into()),
    }
    let mut unsupported = base.clone();
    unsupported.question = "为什么".to_owned();
    unsupported.tool = "devin".to_owned();
    match service.btw_query(&unsupported) {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("未启用工具应拒绝，实际 {response:?}").into()),
    }
    // 没有额度 Provider 时不编造套餐数据。
    assert!(service.tool_quotas().is_empty());
    // GetSessionConfig 的请求类型可在无会话时稳定走 NotFound。
    assert_eq!(
        service
            .session_config(
                &GetSessionConfigRequest {
                    session_id: "s".to_owned()
                }
                .session_id
            )
            .err()
            .map(|error| error.code()),
        Some(ErrorCode::NotFound)
    );
    Ok(())
}
