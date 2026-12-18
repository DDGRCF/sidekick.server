//! Agy 在密钥环超时后会缓存一小时的文件回退。只对可验证的短期故障重试。
//! 不读取密钥环内容或登录文件，不启动交互式登录。
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MARKER: &str = ".gemini/antigravity-cli/cache/antigravity-keyring-unavailable";
const BACKOFF: Duration = Duration::from_secs(300);
static LAST_PROBE: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(PartialEq, Eq)]
enum Login {
    SignedIn,
    SignedOut,
    Unknown,
}

fn status(home: &Path) -> Login {
    let result = Command::new("timeout")
        .args(["-k", "1", "4", "agy", "login", "--status"])
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match result {
        Ok(out) if out.status.success() => Login::SignedIn,
        Ok(out)
            if out.status.code() == Some(1)
                && out.stderr.trim_ascii()
                    == b"Error: not signed in; run 'agy login' to sign in" =>
        {
            Login::SignedOut
        }
        _ => Login::Unknown,
    }
}

fn unlocked() -> bool {
    Command::new("timeout")
        .args([
            "-k",
            "1",
            "2",
            "busctl",
            "--user",
            "--auto-start=no",
            "--allow-interactive-authorization=no",
            "get-property",
            "org.freedesktop.secrets",
            "/org/freedesktop/secrets/aliases/default",
            "org.freedesktop.Secret.Collection",
            "Locked",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"b false")
}

// 仅识别本用户的单链接、私有、精确 UTC 时间戳文件。
fn marker_id(path: &Path, now: i64) -> Option<(u64, u64)> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.len() != 20
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return None;
    }
    let mut raw = [0; 20];
    (&file).read_exact(&mut raw).ok()?;
    if !raw.is_ascii() || raw[19] != b'Z' || raw[10] != b'T' {
        return None;
    }
    let when = super::timefmt::parse_rfc3339(std::str::from_utf8(&raw).ok()?)?;
    (0..3600)
        .contains(&now.saturating_sub(when))
        .then_some((meta.dev(), meta.ino()))
}

fn recover(
    path: &Path,
    now: i64,
    last: &Mutex<Option<Instant>>,
    ready: impl FnOnce() -> bool,
    mut login: impl FnMut() -> Login,
) {
    let Some(id) = marker_id(path, now) else {
        return;
    };
    {
        let Ok(mut previous) = last.try_lock() else {
            return;
        };
        if previous.is_some_and(|start| start.elapsed() < BACKOFF) {
            return;
        }
        *previous = Some(Instant::now());
    }
    if !ready() || login() != Login::SignedOut {
        return;
    }
    let backup = path.with_extension("sidekick-probe");
    if marker_id(path, now) != Some(id)
        || renameat_with(CWD, path, CWD, &backup, RenameFlags::NOREPLACE).is_err()
    {
        return;
    }
    // 新一轮超时可能已经产生了新标记。禁止覆盖 CLI 的新决定。
    let restored = marker_id(&backup, now) == Some(id) && login() == Login::SignedIn;
    if !restored {
        match renameat_with(CWD, &backup, CWD, path, RenameFlags::NOREPLACE) {
            Ok(()) => return,
            Err(rustix::io::Errno::EXIST) if marker_id(path, now).is_some() => {}
            Err(_) => return,
        }
    }
    if marker_id(&backup, now) == Some(id) {
        let _ = fs::remove_file(backup);
    }
}

/// 仅在额度查询或启动 Agy 时运行。正常路径只检查标记，不增加常驻线程。
pub(crate) fn retry_if_needed(home: &Path) {
    recover(
        &home.join(MARKER),
        super::usage::unix_ms_now() / 1000,
        &LAST_PROBE,
        unlocked,
        || status(home),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn checks_auth_and_rolls_back_without_overwriting_new_timeout()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("oms-agy-{}", std::process::id()));
        fs::create_dir(&root)?;
        let path = root.join("timeout");
        let timestamp = "2026-12-17T14:08:17Z";
        let now = crate::runtime::timefmt::parse_rfc3339(timestamp).ok_or("时间")? + 10;
        let run = |ready: bool, signed_in: bool, retry: Login| {
            recover(
                &path,
                now,
                &Mutex::new(None),
                || ready,
                || {
                    if path.exists() {
                        if signed_in {
                            Login::SignedIn
                        } else {
                            Login::SignedOut
                        }
                    } else if retry == Login::SignedIn {
                        Login::SignedIn
                    } else {
                        Login::Unknown
                    }
                },
            );
        };
        fs::write(&path, timestamp)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert!(marker_id(&path, now + 3600).is_none());
        run(false, false, Login::SignedIn);
        assert!(path.exists());
        run(true, true, Login::SignedIn);
        assert!(path.exists());
        run(true, false, Login::Unknown);
        assert_eq!(fs::read_to_string(&path)?, timestamp);
        let last = Mutex::new(None);
        recover(
            &path,
            now,
            &last,
            || true,
            || {
                if !path.exists() {
                    let _ = fs::write(&path, "2026-12-17T14:08:18Z");
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
                }
                Login::SignedOut
            },
        );
        assert_eq!(fs::read_to_string(&path)?, "2026-12-17T14:08:18Z");
        recover(&path, now, &last, || unreachable!(), || unreachable!());
        run(true, false, Login::SignedIn);
        assert!(!path.exists());
        fs::remove_dir(root)?;
        Ok(())
    }
}
