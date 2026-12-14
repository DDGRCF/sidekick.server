//! JSONL 文件枚举与有界读取（对照基线 `fast_index.go` 的文件扫描部分）。
//!
//! 大 transcript 不能整份读进内存：列表页只读头部若干行与尾部若干行来生成
//! 标题、预览与时间戳，`Find` 只读头部 32 KiB 找 `session_meta`。

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::history::HistoryError;

/// 单个 transcript 文件的元数据（路径、文件名、大小、修改时间纳秒）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMeta {
    /// 绝对或相对路径。
    pub path: PathBuf,
    /// 文件名（含 `.jsonl` 后缀）。
    pub name: String,
    /// 字节大小。
    pub size: i64,
    /// 修改时间（Unix 纳秒）。
    pub mod_nano: i64,
}

/// 递归收集 `root` 下的 `.jsonl` 文件，按修改时间从新到旧排序。
///
/// `max_files == 0` 表示不限。根目录不存在时返回空列表而不是错误。
///
/// # Errors
/// 遍历过程中无法读取目录或文件元数据时返回错误（单文件元数据失败会跳过该文件）。
pub fn collect_recent_jsonl(root: &Path, max_files: usize) -> Result<Vec<FileMeta>, HistoryError> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    files.sort_by(|a, b| {
        b.mod_nano
            .cmp(&a.mod_nano)
            .then_with(|| a.path.cmp(&b.path))
    });
    if max_files > 0 && files.len() > max_files {
        files.truncate(max_files);
    }
    Ok(files)
}

fn walk(dir: &Path, out: &mut Vec<FileMeta>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            walk(&path, out);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
        let mod_nano = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|elapsed| i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let name = name.to_owned();
        out.push(FileMeta {
            path,
            name,
            size,
            mod_nano,
        });
    }
}

/// 读头部 `head_max` 字节内的行与尾部 `tail_max` 字节内的行（都去掉空行）。
///
/// 文件不超过 `head_max` 时只返回头部。尾部起点落在行中间时丢弃半行。
///
/// # Errors
/// 打开或读取文件失败时返回错误。
pub fn read_head_and_tail(
    path: &Path,
    size: i64,
    head_max: i64,
    tail_max: i64,
) -> Result<(Vec<String>, Vec<String>), HistoryError> {
    let mut file = fs::File::open(path)?;
    let head = read_lines_limited(&mut file, head_max)?;
    if size <= head_max {
        return Ok((head, Vec::new()));
    }
    let offset = (size - tail_max).max(0);
    file.seek(SeekFrom::Start(u64::try_from(offset).unwrap_or(0)))?;
    let mut raw = Vec::new();
    let mut limited = file.take(u64::try_from(tail_max + 1024).unwrap_or(u64::MAX));
    limited.read_to_end(&mut raw)?;
    if raw.is_empty() {
        return Ok((head, Vec::new()));
    }
    if offset > 0 {
        let Some(newline) = raw.iter().position(|byte| *byte == b'\n') else {
            return Ok((head, Vec::new()));
        };
        raw.drain(..=newline);
    }
    let text = String::from_utf8_lossy(&raw);
    let tail = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    Ok((head, tail))
}

/// 读文件头部至多 `max_lines` 行非空行。
///
/// # Errors
/// 打开或读取文件失败时返回错误。
pub fn read_header_lines(
    path: &Path,
    max_bytes: i64,
    max_lines: usize,
) -> Result<Vec<String>, HistoryError> {
    let mut file = fs::File::open(path)?;
    let mut out = read_lines_limited(&mut file, max_bytes)?;
    out.truncate(max_lines);
    Ok(out)
}

fn read_lines_limited(file: &mut fs::File, max_bytes: i64) -> Result<Vec<String>, HistoryError> {
    file.seek(SeekFrom::Start(0))?;
    let mut raw = Vec::new();
    let mut limited = file.take(u64::try_from(max_bytes).unwrap_or(u64::MAX));
    limited.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    // 截断读取可能丢掉最后一行的一部分：只有原文件更长时才丢尾行。
    if raw.len() as i64 >= max_bytes {
        lines.pop();
    }
    Ok(lines)
}
