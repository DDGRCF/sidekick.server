//! 分块附件上传：偏移/大小校验、SHA-256 校验、原子提交、文件名清洗与目录防逃逸。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sha2::{Digest, Sha256};
use sidekick_core::bridge::media::MediaStore;
use sidekick_core::bridge::media_upload::{
    UploadError, default_ext_for_media, sanitize_upload_filename,
};
use sidekick_core::frames::{MediaKind, UploadMediaRequest};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn workspace(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-upload-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn request(upload_id: &str, total: u64, offset: u64, data: &[u8], eof: bool) -> UploadMediaRequest {
    UploadMediaRequest {
        upload_id: upload_id.to_owned(),
        session_id: "sess-1".to_owned(),
        kind: MediaKind::Image,
        mime_type: "image/png".to_owned(),
        filename: "../evil shot.png".to_owned(),
        total_size: total,
        offset,
        data: data.to_vec(),
        eof,
        sha256_plain: Vec::new(),
    }
}

#[test]
fn sanitize_filenames() -> TResult {
    assert_eq!(
        sanitize_upload_filename("../shots/a b.png", "image/png", MediaKind::Image),
        "a b.png",
        "路径分隔符与上级目录应被剥掉"
    );
    assert_eq!(
        sanitize_upload_filename("photo", "image/png", MediaKind::Image),
        "photo.png",
        "缺扩展名时按 MIME 补"
    );
    assert_eq!(
        sanitize_upload_filename("..", "image/png", MediaKind::Image),
        "attachment.png"
    );
    assert_eq!(
        sanitize_upload_filename("bad:name\u{7}", "image/jpeg", MediaKind::Image),
        "bad_name_.jpg"
    );
    assert_eq!(
        default_ext_for_media(
            "application/vnd.android.package-archive",
            MediaKind::Unspecified
        ),
        ".bin"
    );
    assert_eq!(default_ext_for_media("", MediaKind::Video), ".mp4");
    Ok(())
}

#[test]
fn chunked_upload_commits_and_registers() -> TResult {
    let root = workspace("commit")?;
    let store = MediaStore::new(&[], "");
    let payload = b"fake-png-bytes-for-upload";
    let sum = Sha256::digest(payload).to_vec();

    let first = request("up-1", payload.len() as u64, 0, &payload[..8], false);
    let response = store.receive_upload_chunk("peer", &root.to_string_lossy(), &first, 0)?;
    assert!(!response.committed);
    assert_eq!(response.next_offset, 8);

    let mut second = request("up-1", payload.len() as u64, 8, &payload[8..], true);
    second.sha256_plain = sum.clone();
    let response = store.receive_upload_chunk("peer", &root.to_string_lossy(), &second, 1)?;
    assert!(response.committed);
    assert_eq!(response.next_offset, payload.len() as u64);
    assert_eq!(response.sha256_plain, sum);
    let sha12: String = sum[..12].iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        response.rel_path,
        format!(".sidekick/attachments/{sha12}_evil shot.png")
    );

    // 文件真的落盘，且目录带 .gitignore。
    let committed = root
        .join(".sidekick")
        .join("attachments")
        .join(format!("{sha12}_evil shot.png"));
    assert_eq!(std::fs::read(&committed)?, payload);
    let gitignore = std::fs::read_to_string(root.join(".sidekick/attachments/.gitignore"))?;
    assert_eq!(gitignore, "*\n!.gitignore\n");
    // 上报 0600 权限。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&committed)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // 已登记到媒体库存，可按 id 分块读取。
    let chunk = store.get_chunk(&sha12, 0, 0)?.ok_or("提交后应可读取")?;
    assert_eq!(chunk.total_size, payload.len() as u64);
    assert!(chunk.eof);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn rejects_bad_framing_and_offsets() -> TResult {
    let root = workspace("reject")?;
    let store = MediaStore::new(&[], "");
    let cwd = root.to_string_lossy().to_string();

    // upload_id 缺失 / 过长。
    let mut bad = request("", 10, 0, b"x", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &bad, 0),
        Err(UploadError::InvalidArgument(_))
    ));
    bad.upload_id = "x".repeat(200);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &bad, 0),
        Err(UploadError::InvalidArgument(_))
    ));

    // total_size 为 0 / 超过 16 MiB。
    let mut zero = request("up", 0, 0, b"x", false);
    assert!(store.receive_upload_chunk("peer", &cwd, &zero, 0).is_err());
    zero.total_size = 17 * 1024 * 1024;
    assert!(store.receive_upload_chunk("peer", &cwd, &zero, 0).is_err());

    // 首块偏移非 0。
    let skipped = request("up", 100, 10, b"x", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &skipped, 0),
        Err(UploadError::InvalidArgument(_))
    ));

    // 块溢出。
    let overflow = request("up", 4, 2, b"xxxx", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &overflow, 0),
        Err(UploadError::InvalidArgument(_))
    ));

    // 缺失工作区。
    assert!(matches!(
        store.receive_upload_chunk(
            "peer",
            "/nope/missing",
            &request("up", 4, 0, b"x", false),
            0
        ),
        Err(UploadError::Forbidden(_))
    ));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn rejects_hash_mismatch_and_incomplete_uploads() -> TResult {
    let root = workspace("hash")?;
    let store = MediaStore::new(&[], "");
    let cwd = root.to_string_lossy().to_string();

    // 哈希不匹配。
    let mut wrong = request("up-a", 4, 0, b"abcd", true);
    wrong.sha256_plain = vec![0u8; 32];
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &wrong, 0),
        Err(UploadError::InvalidArgument(_))
    ));
    assert!(store.upload_staging().is_empty(), "失败后应清理会话");

    // 不完整就 eof。
    let short = request("up-b", 4, 0, b"ab", true);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &short, 0),
        Err(UploadError::InvalidArgument(_))
    ));

    // 中途改变 total_size。
    store.receive_upload_chunk("peer", &cwd, &request("up-c", 8, 0, b"ab", false), 0)?;
    let changed = request("up-c", 16, 2, b"cd", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &changed, 0),
        Err(UploadError::InvalidArgument(_))
    ));
    assert!(store.upload_staging().is_empty());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn wrong_offset_mid_upload_aborts() -> TResult {
    let root = workspace("offset")?;
    let store = MediaStore::new(&[], "");
    let cwd = root.to_string_lossy().to_string();
    store.receive_upload_chunk("peer", &cwd, &request("up", 10, 0, b"abcd", false), 0)?;
    let jumped = request("up", 10, 6, b"ef", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &jumped, 0),
        Err(UploadError::InvalidArgument(_))
    ));
    assert!(store.upload_staging().is_empty());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn workspace_lookup_and_stale_pruning() -> TResult {
    let root = workspace("staging")?;
    let store = MediaStore::new(&[], "");
    let cwd = root.to_string_lossy().to_string();
    assert!(store.upload_workspace("peer", "up", "sess-1").is_none());
    store.receive_upload_chunk("peer", &cwd, &request("up", 10, 0, b"abcd", false), 0)?;
    assert_eq!(
        store.upload_workspace("peer", "up", "sess-1"),
        Some(root.to_string_lossy().to_string())
    );
    // session 不匹配时不可见。
    assert!(store.upload_workspace("peer", "up", "other").is_none());
    assert_eq!(store.upload_staging().len(), 1);

    // 空闲超时后被回收（10 分钟）。
    store
        .upload_staging()
        .prune_stale(sidekick_core::bridge::media_upload::UPLOAD_IDLE_TTL_MS + 1);
    assert!(store.upload_staging().is_empty());
    // 暂存文件已删除。
    let leftovers: Vec<PathBuf> = std::fs::read_dir(root.join(".sidekick/attachments"))?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with(".upload-"))
                .unwrap_or(false)
        })
        .collect();
    assert!(leftovers.is_empty(), "遗留暂存文件：{leftovers:?}");
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn attachments_dir_cannot_escape_workspace() -> TResult {
    // 工作区里的 `.sidekick` 是指向外部目录的软链接：必须拒绝。
    let root = workspace("escape")?;
    let outside = workspace("outside")?;
    std::os::unix::fs::symlink(&outside, root.join(".sidekick"))?;
    let store = MediaStore::new(&[], "");
    let result = store.receive_upload_chunk(
        "peer",
        &root.to_string_lossy(),
        &request("up", 4, 0, b"abcd", false),
        0,
    );
    assert!(
        matches!(result, Err(UploadError::Forbidden(_))),
        "越界目录应被拒绝，得到 {result:?}"
    );
    // 基线先 MkdirAll 再校验软链接，因此空目录可能已建在外部；关键是**不允许**
    // 任何文件落进去。
    let written: Vec<PathBuf> = std::fs::read_dir(outside.join("attachments"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    assert!(written.is_empty(), "外部目录不应写入文件：{written:?}");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&outside);
    Ok(())
}

#[test]
fn concurrent_uploads_are_bounded() -> TResult {
    let root = workspace("bounded")?;
    let store = MediaStore::new(&[], "");
    let cwd = root.to_string_lossy().to_string();
    for index in 0..sidekick_core::bridge::media_upload::MAX_ACTIVE_UPLOADS {
        let upload_id = format!("up-{index}");
        store.receive_upload_chunk("peer", &cwd, &request(&upload_id, 10, 0, b"abcd", false), 0)?;
    }
    let extra = request("up-extra", 10, 0, b"abcd", false);
    assert!(matches!(
        store.receive_upload_chunk("peer", &cwd, &extra, 0),
        Err(UploadError::Internal(_))
    ));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// 便于在测试里拿到绝对路径（相对路径在 CI 下可能不是绝对）。
#[allow(dead_code)]
fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
