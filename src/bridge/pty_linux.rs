//! Linux 控制终端的创建与子进程启动，返回后由 PtyAttachment 管理其生命周期。
use super::{Child, ErrorCode, Path, PtyError};
use rustix::fd::AsFd;
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};

pub(super) const LAUNCHER: &str = "setsid";

pub(super) fn spawn(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &[(String, String)],
    clamped_cols: u32,
    clamped_rows: u32,
) -> Result<(std::fs::File, Child, String), PtyError> {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("open pty: {error}")))?;
    grantpt(&master)
        .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("grant pty: {error}")))?;
    unlockpt(&master)
        .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("unlock pty: {error}")))?;
    let slave_path = ptsname(&master, Vec::new())
        .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("pty name: {error}")))?;
    let slave_text = slave_path.to_string_lossy().to_string();
    // Docker 中 Bridge 可能是会话首进程。打开 slave 时禁止它抢先取得
    // 控制终端，否则随后 setsid -c 的 TIOCSCTTY 会被内核拒绝。
    let slave = std::fs::OpenOptions::new()
        .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
        .read(true)
        .write(true)
        .open(&slave_text)
        .map_err(|error| PtyError::new(ErrorCode::Internal, &format!("open pty slave: {error}")))?;
    let _ = tcsetwinsize(
        slave.as_fd(),
        Winsize {
            ws_col: clamped_cols as u16,
            ws_row: clamped_rows as u16,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    );

    let stdin = Stdio::from(slave.try_clone().map_err(|error| {
        PtyError::new(ErrorCode::Internal, &format!("clone pty slave: {error}"))
    })?);
    let stdout = Stdio::from(slave.try_clone().map_err(|error| {
        PtyError::new(ErrorCode::Internal, &format!("clone pty slave: {error}"))
    })?);
    let stderr = Stdio::from(slave);

    let mut command = Command::new(LAUNCHER);
    command
        .arg("-c")
        .arg("--wait")
        .arg(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(key, value)| (key.clone(), value.clone())))
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    let child = command.spawn().map_err(|error| {
        PtyError::new(ErrorCode::Internal, &format!("spawn pty child: {error}"))
    })?;
    let master_file = std::fs::File::from(master);
    Ok((master_file, child, slave_text))
}
