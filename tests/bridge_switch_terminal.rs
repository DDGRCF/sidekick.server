//! 切换到终端：参数校验、未知会话与已存在终端会话。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, SwitchToTerminalRequest};
use sidekick_core::local_rpc::{SessionBackend, TerminalBackend};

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
        tools: vec!["codex".to_owned(), "pi".to_owned()],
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
    sidekick_core::state::save(
        &base.join("state"),
        &sidekick_core::state::Record {
            key: sid.clone(),
            tool: "codex".into(),
            cwd: cwd.clone(),
            instance_id: "a1b2c3d4".into(),
            conversation: Some(sidekick_core::state::Conversation {
                id: "existing".into(),
                provider: "codex".into(),
                resumable: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    )?;
    let resume = service.start_session("codex", &cwd, "existing", "");
    assert!(matches!(resume, Err(ref e) if e.code() == ErrorCode::Unavailable));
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

#[test]
fn pi_busy_and_stale_status_never_replace_the_terminal() -> TResult {
    use sidekick_core::frames::{NativeStart, StartSessionRequest, StartSessionRequestTarget};
    let socket = format!("sidekick-pi-{}", std::process::id());
    let (service, base, cwd) = service_with_socket(&socket)?;
    let sid = sidekick_core::sid::generate_sid("pi", &cwd, "/home/test", &cwd, Some("a1b2c3d4"))
        .map_err(|e| format!("sid: {e}"))?;
    let tmux = || {
        let mut cmd = std::process::Command::new("tmux");
        cmd.args(["-L", &socket]);
        cmd
    };
    let pane = tmux()
        .args([
            "new-session",
            "-d",
            "-s",
            &sid,
            "-c",
            &cwd,
            "-P",
            "-F",
            "#{pane_pid}",
            "sleep",
            "30",
        ])
        .output()?;
    assert!(pane.status.success());
    let pid = String::from_utf8(pane.stdout)?.trim().parse::<i64>()?;
    let dir = base.join("state/pi-terminal");
    std::fs::create_dir_all(&dir)?;
    let request = StartSessionRequest {
        tool: "pi".into(),
        cwd,
        target: Some(StartSessionRequestTarget::Native(NativeStart {
            source_terminal_id: sid.clone(),
        })),
        ..Default::default()
    };
    for (busy, process) in [(true, pid), (false, pid + 1)] {
        std::fs::write(
            dir.join("a1b2c3d4.status"),
            serde_json::json!({"pid":process,"revision":1,"busy":busy,"id":"mock","saved":false})
                .to_string(),
        )?;
        let response = service.start_remote(&request);
        assert!(matches!(response,Err(ref e) if e.code()==ErrorCode::Unavailable));
        assert!(tmux().args(["has-session", "-t", &sid]).status()?.success());
    }
    service.stop_session(&sid)?;
    std::fs::remove_dir_all(base)?;
    Ok(())
}

#[test]
fn standalone_shell_is_builtin_and_creates_distinct_terminals() -> TResult {
    use sidekick_core::frames::{PtyStart, StartSessionRequest, StartSessionRequestTarget};
    let socket = format!("oms-shell-{}", std::process::id());
    let (restricted, base, cwd) = service_with_socket(&socket)?;
    let request = StartSessionRequest {
        tool: "shell".into(),
        cwd: cwd.clone(),
        target: Some(StartSessionRequestTarget::Pty(PtyStart {
            cols: 80,
            rows: 24,
        })),
        ..Default::default()
    };
    for denied in [
        StartSessionRequest {
            tool: "claude".into(),
            ..request.clone()
        },
        StartSessionRequest {
            cwd: base.to_string_lossy().into_owned(),
            ..request.clone()
        },
    ] {
        let Err(error) = restricted.start_remote(&denied) else {
            return Err("不应启动未启用的 Agent 或越界终端".into());
        };
        assert_eq!(error.code(), ErrorCode::Forbidden);
    }
    let result = (|| -> TResult {
        let first = restricted
            .start_remote(&request)
            .map_err(|e| e.message().to_owned())?;
        let second = restricted
            .start_remote(&request)
            .map_err(|e| e.message().to_owned())?;
        if !first.live || !second.live || first.id == second.id {
            return Err("独立终端必须存活且编号不同".into());
        }
        for terminal in [first, second] {
            let record = sidekick_core::state::read(&base.join("state"), &terminal.id)
                .ok_or("未保存独立终端的工作目录")?;
            assert_eq!(record.cwd, cwd);
            assert_eq!(record.instance_id, terminal.instance_id);
            assert!(record.conversation.is_none());
            restricted
                .open_pty(&terminal.id)
                .map_err(|e| e.message().to_owned())?;
            restricted.close_pty(&terminal.id);
        }
        Ok(())
    })();
    let _ = std::process::Command::new("tmux")
        .args(["-L", &socket, "kill-server"])
        .output();
    std::fs::remove_dir_all(base)?;
    result
}
