//! P1.3 测试共享的隔离临时目录（仅测试使用）。
#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// 自动清理的唯一临时目录，位于系统临时目录下，不碰真实用户数据。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    /// 在系统临时目录中新建唯一空目录。
    ///
    /// # Errors
    /// 创建失败时返回底层 io 错误。
    pub fn new(name: &str) -> io::Result<Self> {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "sidekick-p13-{}-{name}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    /// 临时目录路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 在临时目录中写入 UTF-8 文件（父目录自动创建）。
    ///
    /// # Errors
    /// 写入失败时返回底层 io 错误。
    pub fn write(&self, rel: &str, content: &str) -> io::Result<PathBuf> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, content)?;
        Ok(target)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
