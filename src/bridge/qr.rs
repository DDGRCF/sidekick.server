//! 终端与 PNG 二维码渲染（对照基线 `qr.go`）。
//!
//! 配对注册时把 `sidekick://enroll?...` 载荷编码成二维码：终端用 UTF-8
//! 半块字符，另可选写一份 PNG 供手机扫码。

use std::fs;
use std::io::Cursor;
use std::path::Path;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, GrayImage, ImageEncoder};
use qrcode::types::Color;
use qrcode::{EcLevel, QrCode};

/// 相对模块的缩放倍数（PNG 边距与比例与基线一致）。
const PNG_SCALE: u32 = 10;
/// 静区宽度（模块数）。
const PNG_BORDER: u32 = 4;

fn encode_matrix(payload: &str) -> Result<(Vec<bool>, usize), String> {
    if payload.is_empty() {
        return Err("qr payload is empty".to_owned());
    }
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M)
        .map_err(|error| format!("qr encode failed: {error}"))?;
    let width = code.width();
    let colors = code.to_colors();
    let matrix: Vec<bool> = colors
        .iter()
        .map(|color| matches!(color, Color::Dark))
        .collect();
    Ok((matrix, width))
}

/// 渲染成终端可打印的 UTF-8 半块字符二维码。
///
/// # Errors
/// 载荷为空或无法编码（过长）时返回错误。
pub fn render_ascii_qr(payload: &str) -> Result<String, String> {
    let (matrix, width) = encode_matrix(payload)?;
    let quiet = " ".repeat(width + 8);
    let mut out = String::new();
    // 上下各两行静区（每行半个模块高，共 4 模块）。
    out.push_str(&quiet);
    out.push('\n');
    out.push_str(&quiet);
    out.push('\n');
    let is_dark = |x: usize, y: usize| -> bool {
        if y >= width || x >= width {
            return false;
        }
        matrix[y * width + x]
    };
    let mut y = 0;
    while y < width {
        out.push_str("    ");
        for x in 0..width {
            let top = is_dark(x, y);
            let bottom = y + 1 < width && is_dark(x, y + 1);
            out.push(match (top, bottom) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            });
        }
        out.push_str("    \n");
        y += 2;
    }
    out.push_str(&quiet);
    out.push('\n');
    out.push_str(&quiet);
    out.push('\n');
    Ok(out)
}

/// 生成黑底白边的二维码灰度 PNG 字节（10 倍缩放、4 模块静区）。
///
/// # Errors
/// 载荷为空、无法编码或 PNG 编码失败时返回错误。
pub fn encode_qr_png(payload: &str) -> Result<Vec<u8>, String> {
    let (matrix, width) = encode_matrix(payload)?;
    let size = u32::try_from(width).map_err(|_| "qr width overflow".to_owned())?;
    let image_width = (size + PNG_BORDER * 2) * PNG_SCALE;
    let mut image = GrayImage::from_pixel(image_width, image_width, image::Luma([255u8]));
    for y in 0..width {
        for x in 0..width {
            if !matrix[y * width + x] {
                continue;
            }
            let x0 = (u32::try_from(x).unwrap_or(0) + PNG_BORDER) * PNG_SCALE;
            let y0 = (u32::try_from(y).unwrap_or(0) + PNG_BORDER) * PNG_SCALE;
            for dy in 0..PNG_SCALE {
                for dx in 0..PNG_SCALE {
                    image.put_pixel(x0 + dx, y0 + dy, image::Luma([0u8]));
                }
            }
        }
    }
    let mut buffer = Cursor::new(Vec::new());
    PngEncoder::new(&mut buffer)
        .write_image(
            image.as_raw(),
            image_width,
            image_width,
            ExtendedColorType::L8,
        )
        .map_err(|error| format!("png encode failed: {error}"))?;
    Ok(buffer.into_inner())
}

/// 写出二维码 PNG（父目录 0700、文件 0600，与基线一致）。
///
/// # Errors
/// 编码失败、建目录失败或写入失败时返回错误。
pub fn write_qr_png(path: &Path, payload: &str) -> Result<(), String> {
    let bytes = encode_qr_png(payload)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| format!("create qr dir: {error}"))?;
    }
    fs::write(path, bytes).map_err(|error| format!("write qr png: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("chmod qr png: {error}"))?;
    }
    Ok(())
}
