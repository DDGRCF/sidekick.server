//! 媒体上传：分块提交、工作区校验与未知会话/媒体错误。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sha2::{Digest, Sha256};
use sidekick_core::bridge::service::BridgeService;
use sidekick_core::config::BridgeConfig;
use sidekick_core::frames::{ErrorCode, GetMediaRequest, MediaKind, UploadMediaRequest};
use sidekick_core::local_rpc::WorkspaceBackend;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    service: BridgeService,
    dir: std::path::PathBuf,
    base: std::path::PathBuf,
    sid: String,
}

fn fixture() -> Result<Fixture, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let base =
        std::env::temp_dir().join(format!("sidekick-upload-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let dir = base.join("ws");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(&state_dir)?;
    let cwd = dir.to_string_lossy().into_owned();
    let sid = sidekick_core::sid::generate_sid(
        "codex",
        &cwd,
        &std::env::var("HOME").unwrap_or_default(),
        &cwd,
        Some("12345678"),
    )
    .map_err(|error| format!("sid: {error}"))?;
    sidekick_core::state::save(
        &state_dir,
        &sidekick_core::state::Record {
            key: sid.clone(),
            tool: "codex".to_owned(),
            cwd: dir.to_string_lossy().into_owned(),
            instance_id: "12345678".to_owned(),
            ..Default::default()
        },
    )?;
    let config = BridgeConfig {
        workspaces: vec![dir.to_string_lossy().into_owned()],
        tools: vec!["codex".to_owned()],
        state_dir: state_dir.to_string_lossy().into_owned(),
        ..Default::default()
    };
    let service = BridgeService::new(config).map_err(|error| format!("config: {error}"))?;
    Ok(Fixture {
        service,
        dir,
        base,
        sid,
    })
}

fn sha256(data: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().to_vec()
}

fn upload(sid: &str, offset: u64, total: u64, data: &[u8], sha: &[u8]) -> UploadMediaRequest {
    UploadMediaRequest {
        upload_id: "u1".to_owned(),
        session_id: sid.to_owned(),
        kind: MediaKind::Image,
        mime_type: "text/plain".to_owned(),
        filename: "note.txt".to_owned(),
        total_size: total,
        offset,
        data: data.to_vec(),
        eof: offset + data.len() as u64 >= total,
        sha256_plain: sha.to_vec(),
    }
}

#[test]
fn upload_chunks_commit_into_workspace() -> TResult {
    let fixture = fixture()?;
    // 两块：4 字节未完成，6 字节完成。
    let sum = sha256(b"hello-file");
    let first = fixture
        .service
        .upload_media("peer-1", &upload(&fixture.sid, 0, 10, b"hell", &sum))?;
    assert!(!first.committed);
    assert_eq!(first.next_offset, 4);
    let second = fixture
        .service
        .upload_media("peer-1", &upload(&fixture.sid, 4, 10, b"o-file", &sum))?;
    assert!(second.committed);
    assert_eq!(second.next_offset, 10);
    assert!(second.rel_path.starts_with(".docklet/attachments/"));
    assert!(
        second.rel_path.ends_with("_note.txt"),
        "同名文件应带哈希前缀避免覆盖: {}",
        second.rel_path
    );
    let saved = std::fs::read(fixture.dir.join(&second.rel_path))?;
    assert_eq!(saved, b"hello-file");

    // 未知媒体 id → NotFound。
    match fixture.service.get_media(&GetMediaRequest {
        media_id: "missing".to_owned(),
        offset: 0,
        limit: 0,
    }) {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("未知媒体不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn upload_rejects_unknown_session_and_oversize_chunk() -> TResult {
    let fixture = fixture()?;
    match fixture
        .service
        .upload_media("peer-1", &upload("ghost", 0, 10, b"x", &[]))
    {
        Err(error) => assert_eq!(error.code(), ErrorCode::NotFound),
        Ok(response) => return Err(format!("未知会话不应成功: {response:?}").into()),
    }
    // 单块超过 512 KiB 上限 → INVALID_ARGUMENT。
    let oversized = vec![0u8; 1024 * 1024 + 1];
    match fixture.service.upload_media(
        "peer-1",
        &upload(&fixture.sid, 0, oversized.len() as u64, &oversized, &[]),
    ) {
        Err(error) => assert_eq!(error.code(), ErrorCode::InvalidArgument),
        Ok(response) => return Err(format!("超大块不应成功: {response:?}").into()),
    }
    let _ = std::fs::remove_dir_all(&fixture.base);
    Ok(())
}

#[test]
fn outside_link_and_card_share_file_but_not_directory_access() -> TResult {
    use sidekick_core::frames::{ListDirRequest, Message, Part, ReadFileRequest, Role, TextPart};
    let fixture = fixture()?;
    let path = fixture.base.join("outside test.HTML");
    std::fs::write(&path, "<h1>hello</h1>")?;
    let url = format!("file://{}", path.to_string_lossy().replace(' ', "%20"));
    let full = path.to_string_lossy().into_owned();
    let cwd = fixture.dir.to_string_lossy();
    let file = fixture
        .service
        .read_file(&ReadFileRequest {
            rel_path: full.clone(),
            ..Default::default()
        })
        .map_err(|e| e.message().to_owned())?;
    assert_eq!(file.data, b"<h1>hello</h1>");
    assert!(
        fixture
            .service
            .list_dir(&ListDirRequest {
                cwd: fixture.base.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .is_err()
    );
    let mut msg = Message {
        role: Role::Assistant,
        parts: vec![Part::Text(TextPart {
            text: format!("![doc]({url}) ![dup]({url})"),
        })],
        ..Default::default()
    };
    fixture.service.attach_files(&cwd, &mut msg);
    fixture.service.attach_files(&cwd, &mut msg);
    assert_eq!(msg.parts.len(), 2);
    let Part::Media(media) = &msg.parts[1] else {
        return Err("应产生附件".into());
    };
    assert_eq!(media.mime_type, "text/html");
    assert_eq!(media.path, full);
    assert!(media.thumbnail.is_empty());
    let request = GetMediaRequest {
        media_id: media.media_id.clone(),
        ..Default::default()
    };
    let chunk = fixture
        .service
        .get_media(&request)
        .map_err(|e| e.message().to_owned())?;
    assert_eq!(chunk.sha256_plain, sha256(&file.data));
    assert_eq!(chunk.data, file.data);
    std::fs::write(path, "updated")?;
    assert!(fixture.service.get_media(&request).is_err());
    std::fs::remove_dir_all(fixture.base)?;
    Ok(())
}

#[test]
fn interleaved_uploads_keep_independent_staging_files() -> TResult {
    let f = fixture()?;
    for peer in ["a", "b"] {
        f.service
            .upload_media(peer, &upload(&f.sid, 0, 2, peer.as_bytes(), &[]))?;
    }
    for (peer, bytes) in [("a", b"aa"), ("c", b"cc"), ("b", b"bb")] {
        if peer == "c" {
            f.service
                .upload_media(peer, &upload(&f.sid, 0, 2, b"c", &[]))?;
        }
        let result = f
            .service
            .upload_media(peer, &upload(&f.sid, 1, 2, peer.as_bytes(), &sha256(bytes)))?;
        assert_eq!(std::fs::read(f.dir.join(result.rel_path))?, bytes);
    }
    std::fs::remove_dir_all(f.base)?;
    Ok(())
}
