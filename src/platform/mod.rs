//! 主机标识、进程元数据和可用的本地后端。其他 Unix 系统不探测 Linux 虚拟文件。
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::{process, terminal};

#[cfg(any(not(target_os = "linux"), test))]
mod portable;
#[cfg(not(target_os = "linux"))]
pub(crate) use portable::{process, terminal};

/// Linux 内置工作进程。macOS 只接受同一应用包内、固定名称的可执行文件。
pub(crate) fn preview_worker() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if cfg!(all(target_os = "linux", feature = "desktop-preview")) {
        return Some(exe);
    }
    if cfg!(target_os = "macos") {
        return mac_worker(&exe).filter(|worker| crate::runtime::is_executable(worker));
    }
    None
}

fn mac_worker(bridge: &std::path::Path) -> Option<std::path::PathBuf> {
    let directory = bridge.parent()?;
    if !bridge.ends_with("Contents/MacOS/sidekick-bridge")
        || directory.parent()?.parent()?.extension()? != "app"
    {
        return None;
    }
    let worker = directory.join("Docklet");
    (!worker.is_symlink()).then_some(worker)
}

pub(crate) fn hostname() -> Option<String> {
    let info = rustix::system::uname();
    let name = info.nodename().to_str().ok()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// 父进程只缓存有界的后端标识，工作进程检查具体设备、路径和插件。
pub(crate) fn video_cache_key(value: &str) -> Option<&str> {
    let (owner, path) = value.split_once(':')?;
    let valid = |s: &str| {
        (1..=24).contains(&s.len())
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    };
    (valid(owner) && valid(path)).then_some(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn mac_preview_requires_bundled_program() {
        use std::path::Path;
        let worker = |name: &str| super::mac_worker(Path::new(name));
        assert_eq!(
            worker("/Mock.app/Contents/MacOS/sidekick-bridge").as_deref(),
            Some(Path::new("/Mock.app/Contents/MacOS/Docklet"))
        );
        assert!(worker("/tmp/sidekick-bridge").is_none());
        assert!(worker("/foo/Contents/MacOS/sidekick-bridge").is_none());
        assert!(worker("/Mock.app/Contents/MacOS/other").is_none());
    }

    #[test]
    fn cache_keys_are_bounded_and_not_paths() {
        for value in [
            "",
            "va:",
            "a:b:c",
            "amd:../../",
            "a:b\n",
            "a:1234567890123456789012345",
        ] {
            assert_eq!(super::video_cache_key(value), None);
        }
        assert_eq!(
            super::video_cache_key("amd:va-system"),
            Some("amd:va-system")
        );
    }
}

#[cfg(test)]
mod portable_tests {
    use super::portable::{process, terminal};
    #[test]
    fn unavailable_backend_never_promises_native_capabilities() {
        assert!(!terminal::available(|_| true));
        let result = terminal::spawn("unused", &[], std::path::Path::new("."), &[], 80, 24);
        assert!(matches!(result,Err(e) if e.kind()==std::io::ErrorKind::Unsupported));
        assert!(!process::exists(1));
        assert!(process::cwd(1).is_none());
        assert!(process::open_files(1).next().is_none());
        assert_eq!(process::descendants(1, 8), [1]);
        assert!(process::descendants(1, 0).is_empty());
    }
}
