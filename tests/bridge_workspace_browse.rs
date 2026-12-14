//! 工作区浏览：路径包含、列目录排序与截断、分块读文件与二进制嗅探。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::workspace_browse::{
    DOWNLOAD_FILE_SENTINEL, MAX_DIR_ENTRIES, MAX_READ_FILE_BYTES, list_dir, read_file,
    resolve_absolute_browse_path, resolve_browse_path, resolve_browse_root,
};
use sidekick_core::frames::ErrorCode;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn workspace(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-browse-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write_file(path: &Path, body: &[u8]) -> TResult {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

#[test]
fn path_resolution_stays_inside_root() -> TResult {
    let root = workspace("paths")?;
    write_file(&root.join("a/b.txt"), b"hi")?;
    let resolved_root = resolve_browse_root(&root)?;

    let (path, rel) = resolve_browse_path(&resolved_root, "./a/b.txt")?;
    assert!(path.ends_with("a/b.txt"));
    assert_eq!(rel, "a/b.txt");
    // 根自身。
    let (root_path, rel) = resolve_browse_path(&resolved_root, ".")?;
    assert_eq!(root_path, resolved_root);
    assert_eq!(rel, "");

    // 绝对路径 / NUL / 逃逸 都被拒绝。
    let absolute = resolve_browse_path(&resolved_root, "/etc/passwd");
    assert_eq!(
        absolute.err().map(|error| error.code),
        Some(ErrorCode::InvalidArgument)
    );
    let nul = resolve_browse_path(&resolved_root, "a\0b");
    assert_eq!(
        nul.err().map(|error| error.code),
        Some(ErrorCode::InvalidArgument)
    );
    let escape = resolve_browse_path(&resolved_root, "../");
    assert_eq!(
        escape.err().map(|error| error.code),
        Some(ErrorCode::Forbidden),
        "上级目录存在但逃逸根目录"
    );
    let missing = resolve_browse_path(&resolved_root, "nope.txt");
    assert_eq!(
        missing.err().map(|error| error.code),
        Some(ErrorCode::NotFound)
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn absolute_paths_require_a_workspace() -> TResult {
    let first = workspace("ws1")?;
    let second = workspace("ws2")?;
    write_file(&second.join("x/y.md"), b"doc")?;
    let workspaces = vec![
        first.to_string_lossy().to_string(),
        second.to_string_lossy().to_string(),
    ];

    let (path, rel) =
        resolve_absolute_browse_path(&workspaces, &second.join("x/y.md").to_string_lossy(), "")?;
    assert!(path.ends_with("x/y.md"));
    assert_eq!(rel, "x/y.md");

    // 不在任何工作区内。
    let outside = std::env::temp_dir().join("sk-browse-outside.txt");
    write_file(&outside, b"nope")?;
    let error = resolve_absolute_browse_path(&workspaces, &outside.to_string_lossy(), "")
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, ErrorCode::Forbidden);
    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_dir_all(&first);
    let _ = std::fs::remove_dir_all(&second);
    Ok(())
}

#[test]
fn listing_sorts_directories_first_and_skips_escapes() -> TResult {
    let root = workspace("list")?;
    write_file(&root.join("zeta.txt"), b"z")?;
    write_file(&root.join("Alpha.txt"), b"a")?;
    std::fs::create_dir_all(root.join("sub"))?;
    // 指向工作区之外的软链接不能泄漏。
    let outside = workspace("outside")?;
    write_file(&outside.join("secret.txt"), b"secret")?;
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("link-out"))?;
    // 指向工作区内部的软链接可以出现。
    std::os::unix::fs::symlink(root.join("zeta.txt"), root.join("link-in"))?;

    let listing = list_dir(&root, "")?;
    let names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["sub", "Alpha.txt", "link-in", "zeta.txt"],
        "目录在前、大小写不敏感、逃逸链接被跳过"
    );
    assert!(!listing.truncated);
    assert_eq!(listing.rel_path, "");
    assert_eq!(listing.root_cwd, root.to_string_lossy());
    assert!(listing.entries[0].is_dir);
    assert_eq!(listing.entries[3].size_bytes, 1);

    // 子目录 + 非目录错误。
    let sub = list_dir(&root, "sub")?;
    assert_eq!(sub.rel_path, "sub");
    assert!(sub.entries.is_empty());
    let not_dir = list_dir(&root, "zeta.txt").err().ok_or("应报错")?;
    assert_eq!(not_dir.code, ErrorCode::InvalidArgument);
    let missing = list_dir(&root, "missing").err().ok_or("应报错")?;
    assert_eq!(missing.code, ErrorCode::NotFound);

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[test]
fn listing_truncates_at_limit() -> TResult {
    let root = workspace("truncate")?;
    for index in 0..(MAX_DIR_ENTRIES + 5) {
        write_file(&root.join(format!("f{index:05}.txt")), b"x")?;
    }
    let listing = list_dir(&root, "")?;
    assert_eq!(listing.entries.len(), MAX_DIR_ENTRIES);
    assert!(listing.truncated);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn reads_text_and_binary_in_chunks() -> TResult {
    let root = workspace("read")?;
    let text = "hello world".repeat(100);
    write_file(&root.join("t.txt"), text.as_bytes())?;
    write_file(&root.join("bin.dat"), &[0u8, 1, 2, 3, 0, 5])?;
    let workspaces = vec![root.to_string_lossy().to_string()];

    let first = read_file(&root, "t.txt", 0, 10, &workspaces, "")?;
    assert_eq!(first.total_size, text.len() as u64);
    assert_eq!(first.data, text.as_bytes()[..10].to_vec());
    assert_eq!(first.next_offset, 10);
    assert!(!first.eof);
    assert!(!first.is_binary);
    assert!(!first.truncated);
    assert_eq!(first.rel_path, "t.txt");

    // 默认块。
    let default_chunk = read_file(&root, "t.txt", 0, 0, &workspaces, "")?;
    assert_eq!(
        default_chunk.data.len(),
        text.len(),
        "文件小于默认块时一次读完"
    );
    assert!(default_chunk.eof);

    // 二进制嗅探。
    let binary = read_file(&root, "bin.dat", 0, 0, &workspaces, "")?;
    assert!(binary.is_binary);
    assert_eq!(binary.data.len(), 6);

    // 偏移越界 / 非文件 / 缺失。
    let over = read_file(&root, "t.txt", 1_000_000, 0, &workspaces, "")
        .err()
        .ok_or("应报错")?;
    assert_eq!(over.code, ErrorCode::InvalidArgument);
    let dir = read_file(&root, ".", 0, 0, &workspaces, "")
        .err()
        .ok_or("应报错")?;
    assert_eq!(dir.code, ErrorCode::InvalidArgument);
    let missing = read_file(&root, "nope", 0, 0, &workspaces, "")
        .err()
        .ok_or("应报错")?;
    assert_eq!(missing.code, ErrorCode::NotFound);
    let empty_rel = read_file(&root, "  ", 0, 0, &workspaces, "")
        .err()
        .ok_or("应报错")?;
    assert_eq!(empty_rel.code, ErrorCode::InvalidArgument);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn inline_preview_is_capped_and_download_mode_lifts_it() -> TResult {
    let root = workspace("cap")?;
    let size = (MAX_READ_FILE_BYTES + 4096) as usize;
    write_file(&root.join("big.bin"), &vec![b'a'; size])?;
    let workspaces = vec![root.to_string_lossy().to_string()];

    let first = read_file(&root, "big.bin", 0, 0, &workspaces, "")?;
    assert!(first.truncated, "超过 2 MiB 的内联预览应标记截断");
    // 未指定 limit 时用默认 256 KiB。
    assert_eq!(first.data.len(), 256 * 1024);
    // 显式要求超过 1 MiB 时被夹到 1 MiB。
    let clamped = read_file(&root, "big.bin", 0, 8 * 1024 * 1024, &workspaces, "")?;
    assert_eq!(clamped.data.len(), 1024 * 1024);

    // 越过分页上限后直接 eof。
    let beyond = read_file(&root, "big.bin", MAX_READ_FILE_BYTES, 0, &workspaces, "")?;
    assert!(beyond.eof);
    assert!(beyond.truncated);
    assert!(beyond.data.is_empty());
    assert_eq!(beyond.next_offset, MAX_READ_FILE_BYTES);

    // 下载模式：哨兵值解除 2 MiB 限制，仍按 1 MiB 分块。
    let download = read_file(&root, "big.bin", 0, DOWNLOAD_FILE_SENTINEL, &workspaces, "")?;
    assert!(!download.truncated, "下载模式不应标记截断");
    assert!(!download.eof, "首块不是末尾");
    assert_eq!(download.data.len(), 1024 * 1024);
    // 从 2 MiB 处继续下载能越过内联上限读完剩余字节。
    let tail = read_file(
        &root,
        "big.bin",
        MAX_READ_FILE_BYTES,
        DOWNLOAD_FILE_SENTINEL,
        &workspaces,
        "",
    )?;
    assert_eq!(tail.data.len(), 4096);
    assert!(tail.eof);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn absolute_links_resolve_from_any_workspace() -> TResult {
    let root = workspace("abs-root")?;
    let other = workspace("abs-other")?;
    write_file(&root.join("here.md"), b"root")?;
    write_file(&other.join("there.md"), b"other")?;
    let workspaces = vec![
        root.to_string_lossy().to_string(),
        other.to_string_lossy().to_string(),
    ];

    // 会话根在 root，但散文链接指向 other：应通过。
    let response = read_file(
        &root,
        &other.join("there.md").to_string_lossy(),
        0,
        0,
        &workspaces,
        "",
    )?;
    assert_eq!(response.data, b"other".to_vec());
    assert_eq!(response.rel_path, "there.md");

    // 非白名单绝对路径：拒绝。
    let error = read_file(&root, "/etc/hostname", 0, 0, &workspaces, "")
        .err()
        .ok_or("应拒绝")?;
    assert!(matches!(
        error.code,
        ErrorCode::Forbidden | ErrorCode::NotFound
    ));
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&other);
    Ok(())
}
