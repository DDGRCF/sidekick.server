//! Grok 的命令发现。不能把 PATH 中任意名为 agent 的程序当成 Grok。
use std::path::{Path, PathBuf};

pub(crate) fn candidates(home: &Path) -> Vec<PathBuf> {
    let bin = home.join(".grok/bin");
    vec![bin.join("grok"), bin.join("agent")]
}

fn grok_target(file: &Path, home: &Path) -> bool {
    let Ok(target) = file.canonicalize() else {
        return false;
    };
    if target.file_name().is_some_and(|s| s == "grok") {
        return true;
    }
    let Ok(root) = home.join(".grok").canonicalize() else {
        return false;
    };
    target == root.join("bin/agent")
        || (target.parent() == Some(root.join("downloads").as_path())
            && target
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("grok-")))
}

fn discover(home: &Path, paths: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if home.is_absolute() {
        for file in candidates(home) {
            if super::is_executable(&file) && grok_target(&file, home) {
                return Some(file);
            }
        }
    }
    let paths = paths?;
    let dirs = || std::env::split_paths(paths).filter(|dir| dir.is_absolute());
    dirs()
        .map(|dir| dir.join("grok"))
        .find(|file| super::is_executable(file))
        .or_else(|| {
            dirs()
                .map(|dir| dir.join("agent"))
                .find(|file| super::is_executable(file) && grok_target(file, home))
        })
}

pub(crate) fn resolve(home: &Path) -> Option<PathBuf> {
    // 离线解析注入的其他用户目录时不能借用当前进程的工具。
    let path = std::env::home_dir()
        .filter(|dir| dir == home)
        .and_then(|_| std::env::var_os("PATH"));
    discover(home, path.as_deref())
}

pub(crate) fn program() -> String {
    resolve(&super::quota_providers::default_home())
        .and_then(|p| p.into_os_string().into_string().ok())
        .unwrap_or_else(|| "grok".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn cursor_alias_is_not_grok() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("oms-grok-{}", std::process::id()));
        let bin = root.join(".grok/bin");
        std::fs::create_dir_all(&bin)?;
        let cursor = root.join("cursor-agent");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&cursor, b"#!/bin/sh\nexit 1\n")?;
        std::fs::set_permissions(&cursor, std::fs::Permissions::from_mode(0o700))?;
        symlink(&cursor, root.join("agent"))?;
        symlink(&cursor, bin.join("agent"))?;
        assert_eq!(discover(&root, Some(root.as_os_str())), None);
        std::fs::rename(&cursor, root.join("grok"))?;
        assert_eq!(
            discover(&root, Some(root.as_os_str())),
            Some(root.join("grok"))
        );
        std::fs::remove_dir_all(root)
    }
}
