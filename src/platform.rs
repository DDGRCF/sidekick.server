//! 主机标识、进程元数据和可用的本地后端。其他 Unix 系统不探测 Linux 虚拟文件。
use std::path::PathBuf;

pub(crate) const DESKTOP_PREVIEW: bool =
    cfg!(all(target_os = "linux", feature = "desktop-preview"));

pub(crate) fn hostname() -> Option<String> {
    let info = rustix::system::uname();
    let name = info.nodename().to_str().ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub(crate) fn process_dir(pid: i64) -> Option<PathBuf> {
    (cfg!(target_os = "linux") && pid > 0).then(|| PathBuf::from(format!("/proc/{pid}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_metadata_is_optional() {
        assert!(process_dir(-1).is_none());
        assert!(process_dir(0).is_none());
        assert_eq!(process_dir(1).is_some(), cfg!(target_os = "linux"));
    }
}
