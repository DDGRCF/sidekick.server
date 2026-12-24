//! 同目录写入，保证读者只看到旧版或完整新版。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// 临时文件创建成功后才取得清理权，避免删除其他写入者的文件。
pub(crate) fn staging_file(target: &Path) -> io::Result<(std::path::PathBuf, fs::File)> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut attempts = 0;
    loop {
        attempts += 1;
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = target.with_file_name(format!(".docklet-{}-{seq}.tmp", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
        {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && attempts < 16 => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn replace(target: &Path, data: &[u8]) -> io::Result<()> {
    let (tmp, mut file) = staging_file(target)?;
    let result = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, target));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
