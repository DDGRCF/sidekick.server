//! 工作区管理：可浏览根、目录列表、新建目录与白名单登记规划。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::workspace_manage::{
    allowed_host_browse_roots, browse_host_dirs, expand_path_with_home, is_inside_any_root,
    plan_add_workspace, resolve_allowed_host_dir, resolve_child_host_dir, resolved_workspace_set,
    validate_new_folder_name,
};
use sidekick_core::frames::{AddWorkspaceRequest, ErrorCode};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-wsm-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn touch_dir(path: &Path) -> TResult {
    std::fs::create_dir_all(path)?;
    Ok(())
}

#[test]
fn expands_home_paths() {
    assert_eq!(expand_path_with_home("~", "/home/u"), "/home/u");
    assert_eq!(expand_path_with_home("~/repo", "/home/u"), "/home/u/repo");
    assert_eq!(expand_path_with_home("", "/home/u"), "");
    assert_eq!(expand_path_with_home("/abs", "/home/u"), "/abs");
}

#[test]
fn roots_include_home_and_workspaces() -> TResult {
    let home = temp_dir("home")?;
    let workspace = temp_dir("ws")?;
    // 重复登记不应重复出现。
    let (roots, home_resolved) = allowed_host_browse_roots(
        &[
            workspace.to_string_lossy().to_string(),
            workspace.to_string_lossy().to_string(),
        ],
        &home.to_string_lossy(),
    )
    .map_err(|error| error.message)?;
    assert_eq!(home_resolved, home.to_string_lossy());
    assert_eq!(roots.len(), 2, "home + 一个工作区：{roots:?}");
    assert!(roots.contains(&home.to_string_lossy().to_string()));
    assert!(
        roots.contains(
            &std::fs::canonicalize(&workspace)?
                .to_string_lossy()
                .to_string()
        )
    );

    // 一个可用根都没有 → NOT_FOUND。
    let ghost = home.join("ghost");
    let error = allowed_host_browse_roots(&[ghost.to_string_lossy().to_string()], "")
        .err()
        .ok_or("应报错")?;
    assert_eq!(error.code, ErrorCode::NotFound);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&workspace);
    Ok(())
}

#[test]
fn resolves_allowed_dirs_and_rejects_escapes() -> TResult {
    let home = temp_dir("resolve")?;
    let inside = home.join("project");
    touch_dir(&inside)?;
    let outside = temp_dir("outside")?;
    let (roots, home_resolved) =
        allowed_host_browse_roots(&[], &home.to_string_lossy()).map_err(|error| error.message)?;

    // 空路径 → home。
    assert_eq!(
        resolve_allowed_host_dir(&roots, &home_resolved, "")?,
        home_resolved
    );
    // 相对路径拒绝。
    let relative = resolve_allowed_host_dir(&roots, &home_resolved, "project")
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(relative.code, ErrorCode::InvalidArgument);
    // 越界拒绝。
    let escape = resolve_allowed_host_dir(&roots, &home_resolved, &outside.to_string_lossy())
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(escape.code, ErrorCode::Forbidden);
    // 缺失拒绝。
    let missing =
        resolve_allowed_host_dir(&roots, &home_resolved, &home.join("nope").to_string_lossy())
            .err()
            .ok_or("应拒绝")?;
    assert_eq!(missing.code, ErrorCode::NotFound);
    // 文件不是目录。
    std::fs::write(home.join("file.txt"), b"x")?;
    let not_dir = resolve_allowed_host_dir(
        &roots,
        &home_resolved,
        &home.join("file.txt").to_string_lossy(),
    )
    .err()
    .ok_or("应拒绝")?;
    assert_eq!(not_dir.code, ErrorCode::InvalidArgument);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[test]
fn child_entries_follow_symlinks_only_inside_roots() -> TResult {
    let home = temp_dir("child")?;
    let inside = home.join("inside");
    touch_dir(&inside)?;
    let outside = temp_dir("child-out")?;
    std::os::unix::fs::symlink(&outside, home.join("link-out"))?;
    std::os::unix::fs::symlink(&inside, home.join("link-in"))?;
    std::fs::write(home.join("plain.txt"), b"x")?;
    let (roots, _) =
        allowed_host_browse_roots(&[], &home.to_string_lossy()).map_err(|error| error.message)?;

    assert!(resolve_child_host_dir(&roots, &home.join("inside"), false).is_some());
    assert!(resolve_child_host_dir(&roots, &home.join("plain.txt"), false).is_none());
    assert!(
        resolve_child_host_dir(&roots, &home.join("link-out"), true).is_none(),
        "指向根外的软链接应被跳过"
    );
    assert!(resolve_child_host_dir(&roots, &home.join("link-in"), true).is_some());
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[test]
fn browse_lists_dirs_with_flags() -> TResult {
    let home = temp_dir("browse")?;
    let workspace = home.join("repo");
    touch_dir(&workspace.join(".git"))?;
    touch_dir(&home.join("plain"))?;
    touch_dir(&home.join(".hidden"))?;
    std::fs::write(home.join("file.txt"), b"x")?;
    let workspaces = vec![workspace.to_string_lossy().to_string()];

    let listing = browse_host_dirs(&workspaces, &home.to_string_lossy(), "", false)?;
    let names: Vec<&str> = listing
        .dirs
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, vec!["plain", "repo"], "隐藏目录与文件不出现");
    assert_eq!(listing.workspace_paths, workspaces);
    let repo = listing
        .dirs
        .iter()
        .find(|entry| entry.name == "repo")
        .ok_or("应有 repo")?;
    assert!(repo.is_workspace);
    assert!(repo.is_git_repo);
    let plain = listing
        .dirs
        .iter()
        .find(|entry| entry.name == "plain")
        .ok_or("应有 plain")?;
    assert!(!plain.is_workspace);
    assert!(!plain.is_git_repo);

    // 隐藏目录开启后出现。
    let hidden = browse_host_dirs(&workspaces, &home.to_string_lossy(), "", true)?;
    assert!(hidden.dirs.iter().any(|entry| entry.name == ".hidden"));
    // 父路径与 home 路径。
    assert_eq!(hidden.current_path, home.to_string_lossy());
    assert_eq!(hidden.home_path, home.to_string_lossy());
    let nested = browse_host_dirs(
        &workspaces,
        &home.to_string_lossy(),
        &workspace.to_string_lossy(),
        false,
    )?;
    assert_eq!(nested.parent_path, home.to_string_lossy());

    // 缺失目录。
    let missing = browse_host_dirs(&workspaces, &home.to_string_lossy(), "/nope/missing", false)
        .err()
        .ok_or("应报错")?;
    assert_eq!(missing.code, ErrorCode::NotFound);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn folder_name_validation() -> TResult {
    assert!(validate_new_folder_name("repo").is_ok());
    for bad in ["", ".", "..", "a/b", "a\\b", "a\0b"] {
        assert!(validate_new_folder_name(bad).is_err(), "{bad:?}");
    }
    Ok(())
}

#[test]
fn plan_creates_folder_and_detects_registrations() -> TResult {
    let home = temp_dir("plan")?;
    let parent = home.join("work");
    touch_dir(&parent)?;
    let workspaces = vec![parent.to_string_lossy().to_string()];

    let request = AddWorkspaceRequest {
        parent_path: parent.to_string_lossy().to_string(),
        folder_name: "new-project".to_owned(),
        path: String::new(),
        register_workspace: true,
    };
    let plan = plan_add_workspace(&workspaces, &home.to_string_lossy(), &request)?;
    assert!(plan.created_dir);
    assert!(!plan.already_registered);
    assert!(Path::new(&plan.path).is_dir());
    assert!(plan.path.ends_with("new-project"));

    // 重复创建 → 已存在。
    let duplicate = plan_add_workspace(&workspaces, &home.to_string_lossy(), &request)
        .err()
        .ok_or("应报错")?;
    assert_eq!(duplicate.code, ErrorCode::InvalidArgument);

    // 登记已有工作区 → already_registered。
    let existing = AddWorkspaceRequest {
        parent_path: String::new(),
        folder_name: String::new(),
        path: parent.to_string_lossy().to_string(),
        register_workspace: true,
    };
    let plan = plan_add_workspace(&workspaces, &home.to_string_lossy(), &existing)?;
    assert!(!plan.created_dir);
    assert!(plan.already_registered);

    // 缺参数。
    let empty = AddWorkspaceRequest::default();
    let error = plan_add_workspace(&workspaces, &home.to_string_lossy(), &empty)
        .err()
        .ok_or("应报错")?;
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    // 建目录但缺 parent_path。
    let no_parent = AddWorkspaceRequest {
        folder_name: "x".to_owned(),
        ..Default::default()
    };
    let error = plan_add_workspace(&workspaces, &home.to_string_lossy(), &no_parent)
        .err()
        .ok_or("应报错")?;
    assert_eq!(error.code, ErrorCode::InvalidArgument);

    // 非法目录名。
    let bad_name = AddWorkspaceRequest {
        parent_path: parent.to_string_lossy().to_string(),
        folder_name: "../escape".to_owned(),
        ..Default::default()
    };
    let error = plan_add_workspace(&workspaces, &home.to_string_lossy(), &bad_name)
        .err()
        .ok_or("应报错")?;
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

#[test]
fn workspace_set_and_root_helpers() -> TResult {
    let home = temp_dir("set")?;
    let workspace = home.join("ws");
    touch_dir(&workspace)?;
    let workspaces = vec!["~/ws".to_owned(), workspace.to_string_lossy().to_string()];
    let set = resolved_workspace_set(&workspaces, &home.to_string_lossy());
    let resolved = std::fs::canonicalize(&workspace)?
        .to_string_lossy()
        .to_string();
    assert!(set.contains_key(&resolved));
    assert!(is_inside_any_root(
        &[home.to_string_lossy().to_string()],
        &resolved_path(&workspace)
    ));
    assert!(!is_inside_any_root(
        &[workspace.to_string_lossy().to_string()],
        &home
    ));
    let _ = std::fs::remove_dir_all(&home);
    Ok(())
}

fn resolved_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
