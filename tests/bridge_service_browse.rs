//! 工作区浏览：目录列表、文件读取与越界拒绝。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{
    BrowseHostDirsRequest, ErrorCode, GetWorkspaceContextRequest, ListDirRequest, ListFilesRequest,
    OpenInNvimRequest, ReadFileRequest,
};
use sidekick_core::local_rpc::WorkspaceBackend;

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

fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run_git(dir: &std::path::Path, args: &[&str]) -> TResult {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} 失败").into());
    }
    Ok(())
}

#[test]
fn workspace_context_uses_session_directory_before_app_hint() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.join("sub").to_string_lossy().into_owned();
    let sid = sidekick_core::sid::generate_sid(
        "agy",
        &cwd,
        &std::env::var("HOME").unwrap_or_default(),
        &cwd,
        Some("12345678"),
    )
    .map_err(|error| format!("sid: {error}"))?;
    sidekick_core::state::save(
        &workspace.state_dir,
        &sidekick_core::state::Record {
            key: sid.clone(),
            tool: "agy".into(),
            cwd: cwd.clone(),
            instance_id: "12345678".into(),
            ..Default::default()
        },
    )?;
    for hint in [String::new(), workspace.dir.to_string_lossy().into_owned()] {
        let context = workspace
            .service
            .get_workspace_context(&GetWorkspaceContextRequest {
                session_id: sid.clone(),
                cwd: hint,
                include_diff: false,
            })?;
        assert_eq!(context.cwd, cwd, "应按会话定位工作目录");
    }
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.state_dir));
    Ok(())
}

#[test]
fn workspace_context_reports_git_state() -> TResult {
    if !git_available() {
        return Ok(());
    }
    let workspace = workspace()?;
    run_git(&workspace.dir, &["init", "-q"])?;
    run_git(
        &workspace.dir,
        &["config", "user.email", "test@example.com"],
    )?;
    run_git(&workspace.dir, &["config", "user.name", "test"])?;
    run_git(&workspace.dir, &["add", "."])?;
    run_git(&workspace.dir, &["commit", "-qm", "init"])?;
    std::fs::write(workspace.dir.join("hello.txt"), "changed")?;
    std::fs::write(workspace.dir.join("new.txt"), "new")?;

    let cwd = workspace.dir.to_string_lossy().into_owned();
    let context = workspace
        .service
        .get_workspace_context(&GetWorkspaceContextRequest {
            session_id: "s1".to_owned(),
            cwd: cwd.clone(),
            include_diff: true,
        })?;
    assert!(!context.git_branch.is_empty(), "应识别当前分支");
    assert!(
        context
            .changed_files
            .iter()
            .any(|file| file.path == "hello.txt"),
        "应包含已修改文件: {:?}",
        context.changed_files
    );
    assert!(
        context
            .changed_files
            .iter()
            .any(|file| file.path == "new.txt"),
        "应包含未跟踪文件: {:?}",
        context.changed_files
    );
    assert!(!context.git_diff.is_empty(), "include_diff 应返回 diff");

    let light = workspace
        .service
        .get_workspace_context(&GetWorkspaceContextRequest {
            session_id: "s1".to_owned(),
            cwd,
            include_diff: false,
        })?;
    assert!(light.git_diff.is_empty(), "未请求 diff 时不返回正文");
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.state_dir));
    Ok(())
}

#[test]
fn browse_host_dirs_lists_children_and_rejects_outside() -> TResult {
    let workspace = workspace()?;
    std::fs::create_dir_all(workspace.dir.join(".hidden"))?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    let browse = workspace.service.browse_host_dirs(&BrowseHostDirsRequest {
        path: cwd.clone(),
        include_hidden: false,
    })?;
    assert_eq!(
        browse.current_path,
        std::fs::canonicalize(&workspace.dir)?.to_string_lossy()
    );
    assert!(browse.dirs.iter().any(|dir| dir.name == "sub"));
    assert!(
        !browse.dirs.iter().any(|dir| dir.name == ".hidden"),
        "默认不列隐藏目录"
    );
    assert!(
        !browse.dirs.iter().any(|dir| dir.name == "hello.txt"),
        "只列目录"
    );
    assert!(!browse.workspace_paths.is_empty());

    let with_hidden = workspace.service.browse_host_dirs(&BrowseHostDirsRequest {
        path: cwd,
        include_hidden: true,
    })?;
    assert!(with_hidden.dirs.iter().any(|dir| dir.name == ".hidden"));

    // 允许根之外的目录被拒绝。
    match workspace.service.browse_host_dirs(&BrowseHostDirsRequest {
        path: "/etc".to_owned(),
        include_hidden: false,
    }) {
        Err(error) => assert!(
            matches!(
                error.code(),
                ErrorCode::Forbidden | ErrorCode::InvalidArgument
            ),
            "越界应拒绝，实际 {:?}",
            error.code()
        ),
        Ok(response) => return Err(format!("越界目录不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.state_dir));
    Ok(())
}

#[test]
fn standalone_ignores_editor_registry() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    let registry = serde_json::json!([{"server": workspace.dir.join("hello.txt"), "cwd": cwd}]);
    std::fs::write(
        workspace.state_dir.join("nvim-servers.json"),
        registry.to_string(),
    )?;
    let context = workspace
        .service
        .get_workspace_context(&GetWorkspaceContextRequest {
            cwd: cwd.clone(),
            ..Default::default()
        })?;
    assert_eq!(context.cwd, cwd);
    assert!(!context.nvim_connected);
    assert!(context.nvim_server.is_empty());
    std::fs::remove_dir_all(workspace.state_dir.parent().ok_or("缺少测试目录")?)?;
    Ok(())
}

#[test]
fn open_in_nvim_without_server_reports_not_opened() -> TResult {
    let workspace = workspace()?;
    let cwd = workspace.dir.to_string_lossy().into_owned();
    let response = workspace.service.open_in_nvim(&OpenInNvimRequest {
        session_id: "s1".to_owned(),
        tool: "codex".to_owned(),
        cwd: cwd.clone(),
        conversation_id: "conv-1".to_owned(),
        stop_remote_rpc: false,
    })?;
    assert!(!response.opened, "没有 nvim 实例时不能报告已打开");
    assert!(response.nvim_server.is_empty());
    assert!(!response.message.is_empty());
    // 工作区外 cwd 被拒绝，而不是尝试启动 nvim。
    match workspace.service.open_in_nvim(&OpenInNvimRequest {
        session_id: "s1".to_owned(),
        tool: "codex".to_owned(),
        cwd: "/etc".to_owned(),
        conversation_id: "conv-1".to_owned(),
        stop_remote_rpc: false,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::Forbidden),
        Ok(response) => return Err(format!("工作区外 cwd 不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(workspace.state_dir.parent().unwrap_or(&workspace.state_dir));
    Ok(())
}
