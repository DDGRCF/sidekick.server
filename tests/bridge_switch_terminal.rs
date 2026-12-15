//! 切换到终端：参数与未知会话的错误路径。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, SwitchToTerminalRequest};
use sidekick_core::local_rpc::LocalBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn service() -> Result<(BridgeService, std::path::PathBuf), Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-switch-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config).map_err(|error| format!("config: {error}"))?;
    Ok((service, base))
}

#[test]
fn switch_to_terminal_validates_input_and_session() -> TResult {
    let (service, base) = service()?;
    match service.switch_to_terminal(&SwitchToTerminalRequest {
        session_id: String::new(),
        cols: 80,
        rows: 24,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("空 session_id 不应成功: {response:?}").into()),
    }
    match service.switch_to_terminal(&SwitchToTerminalRequest {
        session_id: "ghost".to_owned(),
        cols: 0,
        rows: 0,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("未知会话不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
