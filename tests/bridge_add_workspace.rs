//! 添加工作区：创建目录、登记、写回配置与越界拒绝。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{AddWorkspaceRequest, ErrorCode};
use sidekick_core::local_rpc::WorkspaceBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    service: BridgeService,
    dir: std::path::PathBuf,
    base: std::path::PathBuf,
    config_path: std::path::PathBuf,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-add-ws-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let config_path = base.join("bridge.toml");
    std::fs::write(
        &config_path,
        format!(
            "workspaces = [\"{}\"]\ntools = [\"codex\"]\nstate_dir = \"{}\"\n",
            dir.display(),
            state_dir.display()
        ),
    )?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config)
        .map_err(|error| format!("config: {error}"))?
        .with_config_path(config_path.clone());
    Ok(Fixture {
        service,
        dir,
        base,
        config_path,
    })
}

#[test]
fn creates_registers_and_persists_workspace() -> TResult {
    let fixture = fixture()?;
    let parent = fixture.dir.to_string_lossy().into_owned();
    let response = fixture.service.add_workspace(&AddWorkspaceRequest {
        parent_path: parent.clone(),
        folder_name: "newproj".to_owned(),
        register_workspace: true,
        ..Default::default()
    })?;
    assert!(response.created_dir);
    assert!(response.added);
    assert!(fixture.dir.join("newproj").is_dir());
    assert!(
        response
            .workspaces
            .iter()
            .any(|workspace| workspace.cwd.ends_with("newproj")),
        "响应应包含新工作区: {:?}",
        response.workspaces
    );
    // 配置写回：文件里出现新工作区路径。
    let saved = std::fs::read_to_string(&fixture.config_path)?;
    assert!(saved.contains("newproj"), "配置未写回: {saved}");

    // 重复添加同一目录：不再创建、不再登记。
    let again = fixture.service.add_workspace(&AddWorkspaceRequest {
        parent_path: parent,
        folder_name: "newproj".to_owned(),
        register_workspace: true,
        ..Default::default()
    })?;
    assert!(!again.created_dir);
    assert!(!again.added);

    // 直接登记已存在的子目录（不创建）。
    let sub = fixture.dir.join("sub");
    std::fs::create_dir_all(&sub)?;
    let direct = fixture.service.add_workspace(&AddWorkspaceRequest {
        path: sub.to_string_lossy().into_owned(),
        register_workspace: true,
        ..Default::default()
    })?;
    assert!(!direct.created_dir);
    assert!(direct.added);
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn rejects_escapes_and_invalid_names() -> TResult {
    let fixture = fixture()?;
    // 越界 parent。
    match fixture.service.add_workspace(&AddWorkspaceRequest {
        parent_path: "/etc".to_owned(),
        folder_name: "x".to_owned(),
        register_workspace: false,
        ..Default::default()
    }) {
        Err(error) => assert!(
            matches!(
                error.code(),
                ErrorCode::Forbidden | ErrorCode::InvalidArgument
            ),
            "越界应拒绝，实际 {:?}",
            error.code()
        ),
        Ok(response) => return Err(format!("越界 parent 不应成功: {response:?}").into()),
    }
    // 非法文件夹名。
    match fixture.service.add_workspace(&AddWorkspaceRequest {
        parent_path: fixture.dir.to_string_lossy().into_owned(),
        folder_name: "../escape".to_owned(),
        register_workspace: false,
        ..Default::default()
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("非法名字不应成功: {response:?}").into()),
    }
    // 空请求。
    match fixture
        .service
        .add_workspace(&AddWorkspaceRequest::default())
    {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("空请求不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}
