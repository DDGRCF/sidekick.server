//! 手机新建空会话的身份隔离。只在子进程中使用临时 HOME 和模拟 Codex。
#![forbid(unsafe_code)]

mod common;

use std::process::Command;

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{
    ErrorCode, NativeStart, StartSessionRequest, StartSessionRequestTarget,
};
use sidekick_core::local_rpc::SessionBackend;

#[test]
fn remote_empty_codex_sessions_have_independent_lifetimes() -> Result<(), Box<dyn std::error::Error>>
{
    const CHILD: &str = "DOCKLET_TEST_EMPTY_CODEX";
    let Some(root) = std::env::var_os(CHILD) else {
        let dir = common::TempDir::new("empty-codex")?;
        let requests = dir.write("requests", "")?;
        // 容器内 /tmp 禁止执行文件，测试程序来自只读挂载的 fixtures。
        std::os::unix::fs::symlink(
            concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/bridge/codex-test.sh"),
            dir.path().join("codex"),
        )?;
        let status = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "remote_empty_codex_sessions_have_independent_lifetimes",
            ])
            .env_clear()
            .env(CHILD, dir.path())
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .status()?;
        assert!(status.success(), "模拟 Codex 子进程验收失败");
        assert_eq!(
            std::fs::read_to_string(requests)?,
            "thread\nthread\nthread\n"
        );
        return Ok(());
    };
    assert_eq!(std::env::var_os("PATH").as_ref(), Some(&root));
    let cwd = std::path::PathBuf::from(root).canonicalize()?;
    let request = StartSessionRequest {
        tool: "codex".into(),
        cwd: cwd.to_string_lossy().into_owned(),
        target: Some(StartSessionRequestTarget::Native(NativeStart::default())),
        ..Default::default()
    };
    let service = BridgeService::new(BridgeConfig {
        workspaces: vec![request.cwd.clone()],
        tools: vec![request.tool.clone()],
        state_dir: cwd.join("state").to_string_lossy().into_owned(),
        ..Default::default()
    })?;
    let first = service.start_remote(&request)?;
    service.stop_session(&first.id)?;
    let second = service.start_remote(&request)?;
    // 模拟第二次关闭尚未到达 Bridge，下一次新建已到达。
    let third = service.start_remote(&request)?;
    assert_ne!(first.id, second.id, "已关闭的空会话不能复用编号");
    assert_ne!(second.id, third.id, "重叠的空会话不能共享编号");
    service.stop_session(&second.id)?;
    let live = service.list_sessions()?;
    assert_eq!(live.len(), 1, "旧关闭请求只能结束原会话");
    assert_eq!(live[0].id, third.id);
    let resume = StartSessionRequest {
        resume_conversation_id: third.conversation.as_ref().ok_or("缺少对话")?.id.clone(),
        ..request
    };
    let duplicate = service.start_remote(&resume).err().ok_or("不应重复恢复")?;
    assert_eq!(duplicate.code(), ErrorCode::Unavailable);
    assert_eq!(
        duplicate.message(),
        "conversation already active or starting"
    );
    service.stop_session(&third.id)?;
    assert!(service.list_sessions()?.is_empty());
    Ok(())
}
