//! 切换到终端：参数校验、未知会话与已存在终端会话。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, SwitchToTerminalRequest};
use sidekick_core::local_rpc::LocalBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn service_with_socket(
    socket: &str,
) -> Result<(BridgeService, std::path::PathBuf, String), Box<dyn std::error::Error>> {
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
        tmux_socket: socket.to_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config).map_err(|error| format!("config: {error}"))?;
    Ok((service, base, dir.to_string_lossy().into_owned()))
}

fn service() -> Result<(BridgeService, std::path::PathBuf), Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let socket = format!("sidekick-sw-{}-{unique}", std::process::id());
    let (service, base, _) = service_with_socket(&socket)?;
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

#[test]
fn switch_to_terminal_returns_existing_terminal_session() -> TResult {
    if std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_err()
    {
        return Ok(());
    }
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let socket = format!("sidekick-sto-{}-{unique}", std::process::id());
    let (service, base, cwd) = service_with_socket(&socket)?;
    let sid = sidekick_core::sid::generate_sid("codex", &cwd, "/home/test", &cwd, Some("a1b2c3d4"))
        .map_err(|error| format!("sid: {error}"))?;
    let status = std::process::Command::new("tmux")
        .args([
            "-L",
            &socket,
            "new-session",
            "-d",
            "-s",
            &sid,
            "-c",
            &cwd,
            "sleep",
            "30",
        ])
        .status()?;
    assert!(status.success(), "tmux new-session 应成功");
    let result = service.switch_to_terminal(&SwitchToTerminalRequest {
        session_id: sid.clone(),
        cols: 80,
        rows: 24,
    });
    let _ = std::process::Command::new("tmux")
        .args(["-L", &socket, "kill-server"])
        .status();
    let response = result?;
    let session = response.session.ok_or("缺 session")?;
    assert_eq!(session.id, sid, "已存在的终端会话应原样返回");
    assert!(session.live, "活着的 tmux 会话应为 live");
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
