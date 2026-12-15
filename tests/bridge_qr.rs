//! 二维码渲染：终端半块字符与 PNG。
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::qr::{encode_qr_png, render_ascii_qr, write_qr_png};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir() -> std::path::PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sidekick-qr-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

const PAYLOAD: &str = "sidekick://enroll?code=ABCD-EFGH&relay=https%3A%2F%2Frelay.example.com";

#[test]
fn ascii_render_has_expected_shape() -> TResult {
    let text = render_ascii_qr(PAYLOAD).map_err(|e| e.to_string())?;
    let lines: Vec<&str> = text.lines().collect();
    // 上下各两行静区。
    let width = lines
        .last()
        .map(|line| line.chars().count())
        .ok_or("应有行")?;
    assert!(width > 25, "宽度应远大于 4 模块静区: {width}");
    for index in [0usize, 1, lines.len() - 2, lines.len() - 1] {
        assert_eq!(lines[index].trim(), "", "静区行应全为空格: {index}");
        assert_eq!(lines[index].chars().count(), width);
    }
    // 数据块行：前后各 4 空格，中间全为半块/全块字符。
    let data_lines = &lines[2..lines.len() - 2];
    assert!(data_lines.len() * 2 >= width - 8);
    for line in data_lines {
        let chars: Vec<char> = line.chars().collect();
        assert_eq!(chars.len(), width);
        assert!(chars[..4].iter().all(|ch| *ch == ' '));
        assert!(chars[width - 4..].iter().all(|ch| *ch == ' '));
        for ch in &chars[4..width - 4] {
            assert!(
                matches!(ch, '█' | '▀' | '▄' | ' '),
                "非法二维码字符: {ch:?}"
            );
        }
    }
    // 同一载荷输出稳定；不同载荷不同。
    assert_eq!(render_ascii_qr(PAYLOAD).map_err(|e| e.to_string())?, text);
    let other = render_ascii_qr("sidekick://enroll?code=WXYZ").map_err(|e| e.to_string())?;
    assert_ne!(other, text);
    // 空载荷拒绝。
    assert!(render_ascii_qr("").is_err());
    Ok(())
}

#[test]
fn ascii_render_contains_finder_pattern() -> TResult {
    // 左上角定位图形：7x7 黑框，第 8 行/列是分隔符。
    let text = render_ascii_qr("sidekick://enroll?code=TEST").map_err(|e| e.to_string())?;
    let lines: Vec<&str> = text.lines().collect();
    let first_row: Vec<char> = lines[2].chars().collect();
    // 去掉 4 空格边距后：第 0 模块行全黑，第 1 模块行黑-白×5-黑，
    // 合并成半块字符就是 `█▀▀▀▀▀█`。
    let top_modules: String = first_row[4..4 + 7].iter().collect();
    assert_eq!(top_modules, "█▀▀▀▀▀█");
    let border_row: Vec<char> = lines[2 + 3].chars().collect();
    // 定位图形第 7 模块行（全黑）与分隔符行（全白）合并为 `▀▀▀▀▀▀▀`。
    assert!(border_row[4..4 + 7].iter().all(|ch| *ch == '▀'));
    Ok(())
}

#[test]
fn png_roundtrip_dimensions_and_colors() -> TResult {
    let bytes = encode_qr_png(PAYLOAD).map_err(|e| e.to_string())?;
    let image = image::load_from_memory(&bytes)?;
    let gray = image.to_luma8();
    // 正方形尺寸 = (模块数 + 8) * 10。
    assert_eq!(gray.width(), gray.height());
    assert_eq!(gray.width() % 10, 0);
    let modules = gray.width() / 10;
    assert!(modules > 21 + 8, "至少 21 模块 + 静区");
    // 最外圈应为白色静区。
    for x in 0..gray.width() {
        assert_eq!(gray.get_pixel(x, 0).0[0], 255);
        assert_eq!(gray.get_pixel(x, gray.height() - 1).0[0], 255);
    }
    // 只出现纯黑与纯白。
    let mut dark = 0usize;
    for pixel in gray.pixels() {
        let value = pixel.0[0];
        assert!(value == 0 || value == 255, "出现灰阶值 {value}");
        if value == 0 {
            dark += 1;
        }
    }
    assert!(dark > 0, "二维码应有黑色模块");
    // 10x10 的块对齐：每个像素与左上角该块颜色一致。
    for y in 0..modules as u32 {
        for x in 0..modules as u32 {
            let sample = gray.get_pixel(x * 10, y * 10).0[0];
            for dy in 0..10 {
                for dx in 0..10 {
                    assert_eq!(
                        gray.get_pixel(x * 10 + dx, y * 10 + dy).0[0],
                        sample,
                        "块 ({x},{y}) 未对齐"
                    );
                }
            }
        }
    }
    assert!(encode_qr_png("").is_err());
    Ok(())
}

#[test]
fn writes_png_with_private_permissions() -> TResult {
    let dir = temp_dir();
    let path = dir.join("nested").join("enroll-qr.png");
    write_qr_png(&path, PAYLOAD).map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&path)?;
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert!(bytes.len() > 100);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "二维码文件应只对属主可读写");
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
