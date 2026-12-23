//! 工作区媒体：路径白名单、分块下发、LRU、候选提取与类型推断。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::media::{
    MAX_THUMBNAIL_BYTES, MediaStore, THUMBNAIL_MAX_DIM, detect_image_mime, entry_sha_id,
    extract_image_candidates, fit_bounds, is_attachable_media_ext, is_subpath, kind_from_media,
    make_thumbnail, mime_type_for_ext, normalize, probe_image_dimensions, read_file_capped,
};
use sidekick_core::frames::MediaKind;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-media-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn write_file(path: &Path, body: &[u8]) -> TResult {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

#[test]
fn extension_whitelist_matches_baseline() {
    for extension in [
        ".png", ".JPEG", ".webp", ".gif", ".mp4", ".mov", ".webm", ".mkv", ".mp3",
    ] {
        assert!(
            is_attachable_media_ext(&extension.to_lowercase()),
            "{extension}"
        );
    }
    // .apk / .pdf 只有显式投递才成卡。
    for extension in [".apk", ".pdf", ".txt", ".json"] {
        assert!(!is_attachable_media_ext(extension), "{extension}");
    }
}

#[test]
fn subpath_containment() {
    assert!(is_subpath(Path::new("/repo"), Path::new("/repo")));
    assert!(is_subpath(Path::new("/repo"), Path::new("/repo/a/b")));
    assert!(!is_subpath(Path::new("/repo"), Path::new("/repo2")));
    assert!(!is_subpath(Path::new("/repo"), Path::new("/etc/passwd")));
    assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
}

#[test]
fn media_types_and_mimes() {
    assert_eq!(mime_type_for_ext(".png"), "image/png");
    assert_eq!(
        mime_type_for_ext(".apk"),
        "application/vnd.android.package-archive"
    );
    assert_eq!(mime_type_for_ext(".unknown"), "application/octet-stream");

    assert_eq!(
        kind_from_media(MediaKind::Unspecified, "image/png", "a.png"),
        MediaKind::Image
    );
    assert_eq!(
        kind_from_media(MediaKind::Unspecified, "video/mp4", "a.mp4"),
        MediaKind::Video
    );
    assert_eq!(
        kind_from_media(MediaKind::Unspecified, "audio/mpeg", "a.mp3"),
        MediaKind::Audio
    );
    // 显式类型优先。
    assert_eq!(
        kind_from_media(MediaKind::Video, "image/png", "a.png"),
        MediaKind::Video
    );

    assert_eq!(detect_image_mime("a.png", b"ignored"), "image/png");
    assert_eq!(
        detect_image_mime("noext", &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/png"
    );
    assert_eq!(
        detect_image_mime("noext", &[0xFF, 0xD8, 0xFF]),
        "image/jpeg"
    );
    assert_eq!(
        detect_image_mime("noext", b"RIFFxxxxWEBPxxxx"),
        "image/webp"
    );
    assert_eq!(
        detect_image_mime("noext", b"plain"),
        "application/octet-stream"
    );
}

#[test]
fn thumbnail_bounds() {
    assert_eq!(fit_bounds(100, 50, 320), (100, 50));
    assert_eq!(fit_bounds(640, 320, 320), (320, 160));
    assert_eq!(fit_bounds(320, 640, 320), (160, 320));
    assert_eq!(fit_bounds(1000, 1, 320), (320, 1));
}

#[test]
fn candidates_prefer_explicit_delivery() {
    let text = "看这里 ![shot](file:///tmp/shot.png) 和 [log](file:///tmp/app.log)\n\
还有裸路径 ./a/b.jpg 与 /tmp/c.webm，以及不认识的 ./x.apk";
    let candidates = extract_image_candidates(text);
    let explicit: Vec<&str> = candidates
        .iter()
        .filter(|candidate| candidate.deliver)
        .map(|candidate| candidate.path.as_str())
        .collect();
    assert_eq!(explicit, vec!["file:///tmp/shot.png"]);
    let bare: Vec<&str> = candidates
        .iter()
        .filter(|candidate| !candidate.deliver)
        .map(|candidate| candidate.path.as_str())
        .collect();
    assert!(bare.contains(&"./a/b.jpg"), "候选：{bare:?}");
    assert!(bare.contains(&"/tmp/c.webm"), "候选：{bare:?}");
    // .apk 不会被裸路径捕获。
    assert!(!bare.iter().any(|path| path.ends_with(".apk")));
    // 普通链接的目标不重复计为裸路径。
    assert!(!bare.iter().any(|path| path.contains("app.log")));
}

#[test]
fn entry_ids_are_short_hex() {
    let sum: Vec<u8> = (0..32).collect();
    assert_eq!(entry_sha_id(&sum), "000102030405060708090a0b");
    assert_eq!(entry_sha_id(&[0xAB]), "ab");
}

#[test]
fn register_and_serve_chunks() -> TResult {
    let store = MediaStore::new("");
    let payload: Vec<u8> = (0..1024).map(|index| (index % 251) as u8).collect();
    let entry = store.register_bytes(&payload, "image/png", "shot.png");
    assert_eq!(entry.size_bytes, 1024);
    assert_eq!(entry.mime_type, "image/png");
    assert_eq!(entry.kind, MediaKind::Image);
    assert_eq!(entry.sha256.len(), 32);
    // 重复登记同一负载返回既有条目。
    let again = store.register_bytes(&payload, "text/plain", "other.bin");
    assert_eq!(again.mime_type, "image/png", "已登记条目不应被覆盖");

    let id = entry_sha_id(&entry.sha256);
    // 默认分块。
    let first = store.get_chunk(&id, 0, 0)?.ok_or("应有条目")?;
    assert_eq!(first.total_size, 1024);
    assert_eq!(first.data.len(), 1024, "默认块小于总量时应一次读完");
    assert!(first.eof);

    // 显式小块。
    let small = store.get_chunk(&id, 100, 400)?.ok_or("应有条目")?;
    assert_eq!(small.data.len(), 400);
    assert_eq!(small.next_offset, 500);
    assert!(!small.eof);
    assert_eq!(&small.data[..], &payload[100..500]);

    // 末尾块。
    let tail = store.get_chunk(&id, 1000, 400)?.ok_or("应有条目")?;
    assert_eq!(tail.data.len(), 24);
    assert!(tail.eof);

    // 越界与不存在。
    assert!(store.get_chunk(&id, 2048, 0).is_err());
    assert!(store.get_chunk(&id, 0, 0).is_ok());
    assert!(store.get_chunk("missing", 0, 0)?.is_none());
    assert!(store.get_chunk("", 0, 0).is_err());
    Ok(())
}

#[test]
fn file_backed_chunks_read_from_disk() -> TResult {
    let root = temp_root("disk");
    let path = root.join("file.bin");
    let payload: Vec<u8> = (0..5000).map(|index| (index % 97) as u8).collect();
    write_file(&path, &payload)?;

    let store = MediaStore::new("");
    let sum = sidekick_core::bridge::media::hash_file_sha256(&path)?;
    let id = entry_sha_id(&sum);
    store.put_item(
        &id,
        sidekick_core::bridge::media::MediaEntry {
            file_path: path.to_string_lossy().to_string(),
            size_bytes: payload.len() as u64,
            mime_type: "application/octet-stream".to_owned(),
            sha256: sum,
            ..Default::default()
        },
    );
    let chunk = store.get_chunk(&id, 1024, 512)?.ok_or("应有条目")?;
    assert_eq!(chunk.data, payload[1024..1536]);
    assert!(!chunk.eof);
    let tail = store.get_chunk(&id, 4800, 512)?.ok_or("应有条目")?;
    assert_eq!(tail.data.len(), 200);
    assert!(tail.eof);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn lru_eviction_bounds_items() -> TResult {
    let store = MediaStore::new("");
    for index in 0..300u32 {
        let payload = index.to_le_bytes();
        store.register_bytes(&payload, "application/octet-stream", "a.bin");
    }
    assert_eq!(
        store.item_count(),
        sidekick_core::bridge::media::MAX_CACHED_MEDIA,
        "条目数应被裁到上限"
    );
    Ok(())
}

#[test]
fn attachment_can_live_outside_workspace() -> TResult {
    let root = temp_root("resolve");
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace)?;
    let inside = workspace.join("pics").join("a.png");
    write_file(&inside, b"png-bytes")?;
    let outside = root.join("secret.png");
    write_file(&outside, b"secret")?;
    let apk = workspace.join("app.apk");
    write_file(&apk, b"apk-bytes")?;

    let store = MediaStore::new("");
    // 相对路径 + 会话 cwd。
    let resolved = store
        .resolve_workspace_media(&workspace.to_string_lossy(), "pics/a.png", false)
        .ok_or("应解析出工作区图片")?;
    assert!(resolved.0.ends_with("a.png"));
    assert_eq!(resolved.1.len(), 9);

    // 下载与预览均可读取工作区外的普通文件。
    assert!(
        store
            .resolve_workspace_media("", &outside.to_string_lossy(), false)
            .is_some()
    );
    // 非白名单扩展名需要显式投递。
    assert!(
        store
            .resolve_workspace_media("", &apk.to_string_lossy(), false)
            .is_none()
    );
    assert!(
        store
            .resolve_workspace_media("", &apk.to_string_lossy(), true)
            .is_some()
    );
    // data: 与 URL 直接拒绝。
    assert!(
        store
            .resolve_workspace_media("", "data:image/png;base64,xx", true)
            .is_none()
    );
    assert!(
        store
            .resolve_workspace_media("", "https://x.test/a.png", false)
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn capped_reads_and_hash_cache() -> TResult {
    let root = temp_root("capped");
    let path = root.join("big.bin");
    write_file(&path, &[7u8; 100])?;
    let capped = read_file_capped(&path, 10)?;
    assert_eq!(capped.len(), 11, "读到上限+1 以便判断超限");
    assert!(read_file_capped(&root.join("missing"), 10).is_err());

    let store = MediaStore::new("");
    let first = store.hash_file_sha256_cached(&path, 100, 1)?;
    let second = store.hash_file_sha256_cached(&path, 100, 1)?;
    assert_eq!(first, second);
    // stat 变了就重新计算。
    let third = store.hash_file_sha256_cached(&path, 100, 2)?;
    assert_eq!(first, third);
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

/// 生成一张渐变测试图。
fn gradient_png(width: u32, height: u32) -> TResultVec {
    let mut image = image::RgbImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8]);
    }
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image).write_to(&mut buffer, image::ImageFormat::Png)?;
    Ok(buffer.into_inner())
}

fn solid_png(width: u32, height: u32) -> TResultVec {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
    let mut buffer = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image).write_to(&mut buffer, image::ImageFormat::Png)?;
    Ok(buffer.into_inner())
}

fn gradient_jpeg(width: u32, height: u32) -> TResultVec {
    let mut image = image::RgbImage::new(width, height);
    for (x, y, pixel) in image.enumerate_pixels_mut() {
        *pixel = image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]);
    }
    let mut buffer = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, 80);
    encoder.encode_image(&image::DynamicImage::ImageRgb8(image))?;
    Ok(buffer)
}

type TResultVec = Result<Vec<u8>, Box<dyn std::error::Error>>;

#[test]
fn probes_dimensions_and_scales_thumbnails() -> TResult {
    let png = gradient_png(640, 320)?;
    let dimensions = probe_image_dimensions(&png).ok_or("应探测出尺寸")?;
    assert_eq!((dimensions.width, dimensions.height), (640, 320));
    assert!(probe_image_dimensions(b"not an image").is_none());

    let thumb = make_thumbnail(&png, "image/png").ok_or("应生成缩略图")?;
    assert!(
        thumb.len() <= MAX_THUMBNAIL_BYTES,
        "缩略图 {} 字节",
        thumb.len()
    );
    let thumb_dimensions = probe_image_dimensions(&thumb).ok_or("缩略图应可解码")?;
    assert!(thumb_dimensions.width <= THUMBNAIL_MAX_DIM);
    assert!(thumb_dimensions.height <= THUMBNAIL_MAX_DIM);
    assert_eq!(thumb_dimensions.width, THUMBNAIL_MAX_DIM, "长边贴到上限");
    assert_eq!(thumb_dimensions.height, 160, "保持宽高比");
    // 噪点渐变 PNG 压缩后可能超过 24 KiB，基线此时回落 JPEG；纯色图才保持 PNG。
    let solid = solid_png(640, 320)?;
    let solid_thumb = make_thumbnail(&solid, "image/png").ok_or("应生成纯色缩略图")?;
    assert_eq!(
        &solid_thumb[..4],
        &[0x89, b'P', b'N', b'G'],
        "纯色 PNG 应仍出 PNG"
    );

    // JPEG 输入按 JPEG 编码。
    let jpeg = gradient_jpeg(640, 480)?;
    let thumb = make_thumbnail(&jpeg, "image/jpeg").ok_or("应生成 JPEG 缩略图")?;
    assert_eq!(&thumb[..3], &[0xFF, 0xD8, 0xFF], "JPEG 魔数");

    // 已经够小：原样返回。
    let small = gradient_png(64, 64)?;
    assert_eq!(
        make_thumbnail(&small, "image/png"),
        Some(small.clone()),
        "小图应原样返回"
    );

    // 不可解码且超限：放弃。
    assert!(make_thumbnail(&[0u8; 40 * 1024], "image/png").is_none());
    Ok(())
}

#[test]
fn registered_images_carry_dimensions_and_thumbnail() -> TResult {
    let png = gradient_png(800, 400)?;
    let store = MediaStore::new("");
    let entry = store.register_bytes(&png, "", "shot.png");
    assert_eq!(entry.mime_type, "image/png");
    assert_eq!((entry.width, entry.height), (800, 400));
    assert!(!entry.thumb.is_empty(), "内联缩略图应有内容");
    assert!(entry.thumb.len() <= MAX_THUMBNAIL_BYTES);
    // 非图片负载不产出尺寸/缩略图。
    let text = store.register_bytes(b"hello world", "text/plain", "a.txt");
    assert_eq!((text.width, text.height), (0, 0));
    // 基线对解码失败的「小负载」原样当缩略图返回（<=24 KiB），这里保持一致。
    assert_eq!(text.thumb, b"hello world".to_vec());
    let big = store.register_bytes(&[0u8; MAX_THUMBNAIL_BYTES + 1], "text/plain", "b.txt");
    assert!(big.thumb.is_empty(), "超限且不可解码时无缩略图");
    Ok(())
}

#[test]
fn auto_preview_ignores_links_examples_and_network() {
    let text = "图：/tmp/a.SVG， /tmp/b.HTML ./img/p.png\n[下载](/tmp/d.html) [view](./img/s.png) [x](file:///tmp/x.svg) https://example.org/a.jpg //example.org/b.png\n`/tmp/code.png`\n```html\n/tmp/sample.svg\n```\n/tmp/file.png.bak";
    let paths: Vec<_> = extract_image_candidates(text)
        .into_iter()
        .map(|c| c.path)
        .collect();
    assert_eq!(paths, ["/tmp/a.SVG", "/tmp/b.HTML", "./img/p.png"]);
}

#[test]
fn cards_are_bounded_versioned_and_assistant_only() -> TResult {
    use sidekick_core::frames::{Message, Part, Role, TextPart};
    let root = temp_root("cards");
    let store = MediaStore::new("");
    let mut text = String::new();
    for index in 0..9 {
        write_file(&root.join(format!("{index}.svg")), b"<svg/>")?;
        text.push_str(&format!("./{index}.svg "));
    }
    let mut msg = Message {
        role: Role::User,
        parts: vec![Part::Text(TextPart { text })],
        ..Default::default()
    };
    store.attach_files(&root.to_string_lossy(), &mut msg);
    assert_eq!(msg.parts.len(), 1);
    msg.role = Role::Assistant;
    let mut replay = msg.clone();
    store.attach_files(&root.to_string_lossy(), &mut msg);
    store.attach_files(&root.to_string_lossy(), &mut replay);
    assert_eq!(msg, replay);
    assert_eq!(msg.parts.len(), 7);
    assert_eq!(store.item_count(), 6);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn uploaded_references_keep_text_and_hide_digest_in_card() -> TResult {
    use sidekick_core::frames::{Message, Part, Role, TextPart};
    let root = temp_root("user-cards");
    let store = MediaStore::new("");
    let file = ".docklet/attachments/0123456789abcdef01234567_截图 1.jpg";
    write_file(&root.join(file), b"image")?;
    let old = file.replace(".docklet", ".sidekick");
    write_file(&root.join(&old), b"image")?;
    for (text, count) in [
        (format!("看看\n\n@{file}"), 2),
        (format!("@{old}"), 1),
        (format!("例子 @{file}"), 1),
        (format!("@{file}\n尾文"), 1),
        (format!("@{file}/../x"), 1),
    ] {
        let original = Part::Text(TextPart { text });
        let mut msg = Message {
            role: Role::User,
            parts: vec![original.clone()],
            ..Default::default()
        };
        store.attach_files(&root.to_string_lossy(), &mut msg);
        assert_eq!(msg.parts[0], original);
        assert_eq!(msg.parts.len(), count);
        if count == 2 {
            assert!(matches!(&msg.parts[1], Part::Media(m) if m.filename == "截图 1.jpg"));
        }
    }
    std::fs::remove_dir_all(root)?;
    Ok(())
}
