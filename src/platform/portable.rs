//! 尚未实现原生后端的 Unix 系统只提供基础会话，不发布虚假的终端能力。
pub(crate) mod process {
    use std::path::PathBuf;
    pub(crate) fn exists(_: i32) -> bool {
        false
    }
    pub(crate) fn cwd(_: i64) -> Option<PathBuf> {
        None
    }
    pub(crate) fn open_files(_: i32) -> impl Iterator<Item = PathBuf> {
        std::iter::empty()
    }
    pub(crate) fn descendants(pid: i32, limit: usize) -> Vec<i32> {
        (pid > 0 && limit > 0).then_some(pid).into_iter().collect()
    }
}
pub(crate) mod terminal {
    use std::{io, path::Path, process::Child};
    pub(crate) fn available(_: impl Fn(&str) -> bool) -> bool {
        false
    }
    pub(crate) fn spawn(
        _: &str,
        _: &[String],
        _: &Path,
        _: &[(String, String)],
        _: u32,
        _: u32,
    ) -> io::Result<(std::fs::File, Child, String)> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
