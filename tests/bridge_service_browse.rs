//! 工作区浏览：目录列表、文件读取与越界拒绝。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, ListDirRequest, ListFilesRequest, ReadFileRequest};
use sidekick_core::local_rpc::LocalBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Workspace {
    service: BridgeService,
    dir: std::path::PathBuf,
    state_dir: std::path::PathBuf,
}

fn workspace() -> Result<Workspace, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-browse-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    std::fs::write(dir.join("hello.txt"), "hello workspace")?;
    std::fs::create_dir_all(dir.join("sub"))?;
    std::fs::write(dir.join("sub").join("nested.txt"), "nested")?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config).map_err(|error| format!("config: {error}"))?;
    Ok(Workspace {
        service,
        dir,
        state_dir,
    })
}

#[test]
fn list_dir_and_read_file_inside_workspace() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    let listing = workspace.service.list_dir(&ListDirRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        rel_path: ".".to_owned(),
    })?;
    assert!(
        listing
            .entries
            .iter()
            .any(|entry| entry.name == "hello.txt")
    );
    assert!(
        listing
            .entries
            .iter()
            .any(|entry| entry.name == "sub" && entry.is_dir)
    );

    let sub = workspace.service.list_dir(&ListDirRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        rel_path: "sub".to_owned(),
    })?;
    assert_eq!(sub.rel_path, "sub");
    assert!(sub.entries.iter().any(|entry| entry.name == "nested.txt"));

    let file = workspace.service.read_file(&ReadFileRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        rel_path: "hello.txt".to_owned(),
        offset: 0,
        limit: 0,
    })?;
    assert_eq!(file.data, b"hello workspace");
    assert!(file.eof);
    assert_eq!(file.total_size, 15);
    Ok(())
}

#[test]
fn browse_rejects_escapes_and_missing_paths() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    // 越界路径被拒绝。
    match workspace.service.list_dir(&ListDirRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        rel_path: "../".to_owned(),
    }) {
        Err(error) => assert!(
            matches!(
                error.code(),
                ErrorCode::Forbidden | ErrorCode::InvalidArgument
            ),
            "越界应拒绝，实际 {:?}",
            error.code()
        ),
        Ok(response) => return Err(format!("越界路径不应成功: {response:?}").into()),
    }
    // 工作区外的 cwd 被拒绝。
    match workspace.service.list_dir(&ListDirRequest {
        session_id: "s1".to_owned(),
        cwd: "/etc".to_owned(),
        rel_path: ".".to_owned(),
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("工作区外 cwd 不应成功: {response:?}").into()),
    }
    // 不存在的文件是 NotFound。
    match workspace.service.read_file(&ReadFileRequest {
        session_id: "s1".to_owned(),
        cwd,
        rel_path: "missing.txt".to_owned(),
        offset: 0,
        limit: 0,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("缺失文件不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.dir));
    Ok(())
}

#[test]
fn list_files_filters_and_rejects_outside_cwd() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    let all = workspace.service.list_files(&ListFilesRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        query: String::new(),
        limit: 0,
    })?;
    assert!(all.files.len() >= 2, "应至少列出两个文件: {:?}", all.files);
    assert!(all.files.iter().any(|file| file.rel_path == "hello.txt"));
    assert!(
        all.files
            .iter()
            .any(|file| file.rel_path == "sub/nested.txt")
    );

    let filtered = workspace.service.list_files(&ListFilesRequest {
        session_id: "s1".to_owned(),
        cwd: cwd.clone(),
        query: "hello".to_owned(),
        limit: 10,
    })?;
    assert!(
        filtered
            .files
            .iter()
            .any(|file| file.rel_path == "hello.txt"),
        "查询应命中 hello.txt: {:?}",
        filtered.files
    );
    match workspace.service.list_files(&ListFilesRequest {
        session_id: "s1".to_owned(),
        cwd: "/etc".to_owned(),
        query: String::new(),
        limit: 0,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("工作区外 cwd 不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.state_dir));
    Ok(())
}
