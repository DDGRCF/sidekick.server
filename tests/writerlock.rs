//! 单写者文件锁（flock）的路径、探测、竞争与释放对照测试（P1.3）。
//!
//! 对照 Go 基线 `internal/writerlock/writerlock_test.go`：
//! `<stateDir>/writer-locks/<provider>-<sha256hex(convID)>.lock`。
//! 竞争既用本进程内第二把独占锁验证，也用独立 Rust 子进程验证。
#![forbid(unsafe_code)]

mod common;

use std::fs;
use std::process::Command;
use std::time::Duration;

use sidekick_core::writerlock::{LockStatus, WriterLockError, acquire_for, held, path, status};

#[test]
fn path_matches_lua_scheme() -> Result<(), Box<dyn std::error::Error>> {
    let got = path(std::path::Path::new("/state"), "devin", "abc")?;
    // sha256("abc") 的已知十六进制摘要。
    assert_eq!(
        got.to_string_lossy(),
        "/state/writer-locks/devin-ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad.lock"
    );
    // provider 不同则路径不同，convID 不同则摘要不同。
    assert_ne!(path(std::path::Path::new("/state"), "codex", "abc")?, got);
    assert_ne!(path(std::path::Path::new("/state"), "devin", "abd")?, got);
    Ok(())
}

#[test]
fn status_free_active_unknown_lifecycle() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("wlock")?;
    let dir = tmp.path();
    assert_eq!(
        status(dir, "devin", "conv-1"),
        LockStatus::Free,
        "缺失锁文件必须为 free"
    );
    assert_eq!(
        status(dir, "", "conv-1"),
        LockStatus::Free,
        "空 provider 必须为 free（Go 语义）"
    );
    assert_eq!(
        status(dir, "devin", ""),
        LockStatus::Free,
        "空 convID 必须为 free（Go 语义）"
    );
    assert_eq!(LockStatus::Free.as_str(), "free");
    assert_eq!(LockStatus::Active.as_str(), "active");
    assert_eq!(LockStatus::Unknown.as_str(), "unknown");

    // 已创建但未持有的锁文件仍为 free。
    let lock_path = path(dir, "devin", "conv-1")?;
    fs::create_dir_all(lock_path.parent().ok_or("锁路径应有父目录")?)?;
    fs::write(&lock_path, b"")?;
    assert_eq!(status(dir, "devin", "conv-1"), LockStatus::Free);

    // 本进程持有期间：探测为 active，第二次申请被拒绝。
    let mut guard = acquire_for(dir, "devin", "conv-1")?;
    assert_eq!(
        status(dir, "devin", "conv-1"),
        LockStatus::Active,
        "持有期间应为 active"
    );
    assert_eq!(held(&lock_path), LockStatus::Active);
    let second = acquire_for(dir, "devin", "conv-1");
    assert!(
        matches!(second, Err(WriterLockError::AlreadyHeld)),
        "同一锁的第二次独占申请应为 AlreadyHeld，实际 {second:?}"
    );
    // 不同会话的锁互不影响。
    let other = acquire_for(dir, "devin", "conv-other")?;
    drop(other);

    // 显式释放后恢复 free 且可重新申请。
    guard.unlock()?;
    assert_eq!(
        status(dir, "devin", "conv-1"),
        LockStatus::Free,
        "释放后应为 free"
    );
    let _again = acquire_for(dir, "devin", "conv-1")?;
    Ok(())
}

#[test]
fn drop_releases_lock() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("wlock-drop")?;
    let dir = tmp.path().to_path_buf();
    {
        let _guard = acquire_for(&dir, "pi", "conv-drop")?;
        assert_eq!(status(&dir, "pi", "conv-drop"), LockStatus::Active);
    }
    assert_eq!(
        status(&dir, "pi", "conv-drop"),
        LockStatus::Free,
        "守卫析构后应释放（意外退出后内核同样释放）"
    );
    assert!(
        acquire_for(&dir, "", "x").is_err(),
        "空 provider 申请应拒绝"
    );
    assert!(acquire_for(&dir, "pi", "").is_err(), "空 convID 申请应拒绝");
    Ok(())
}

#[test]
fn held_by_child_flock_process() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, Read, Write};
    use std::process::Stdio;

    const CHILD: &str = "SIDEKICK_TEST_CHILD_LOCK_DIR";
    if let Some(dir) = std::env::var_os(CHILD) {
        let _lock = acquire_for(std::path::Path::new(&dir), "devin", "conv-2")?;
        println!("LOCK_READY");
        std::io::stdout().flush()?;
        std::io::stdin().read_exact(&mut [0])?;
        return Ok(());
    }
    let tmp = common::TempDir::new("wlock-child")?;
    let dir = tmp.path();
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--exact", "held_by_child_flock_process", "--nocapture"])
        .env(CHILD, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("缺少子进程管道")?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if line.ends_with("LOCK_READY") {
                let _ = tx.send(());
                break;
            }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(5));
    let active = status(dir, "devin", "conv-2");
    let second = acquire_for(dir, "devin", "conv-2");
    let _ = child.kill();
    child.wait()?;
    reader.join().map_err(|_| "读取子进程状态失败")?;
    ready?;
    assert_eq!(active, LockStatus::Active);
    assert!(matches!(second, Err(WriterLockError::AlreadyHeld)));
    assert_eq!(status(dir, "devin", "conv-2"), LockStatus::Free);
    Ok(())
}

#[test]
fn reject_provider_outside_lock_dir() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("invalid-provider")?;
    assert!(acquire_for(tmp.path(), "../other", "conv").is_err());
    assert_eq!(status(tmp.path(), "../other", "conv"), LockStatus::Unknown);
    Ok(())
}

#[test]
fn held_unknown_on_unstatable_path() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("wlock-unknown")?;
    // 用普通文件作父目录，即使以 root 运行也能稳定复现 ENOTDIR。
    let file = tmp.write("not-a-dir", "")?;
    assert_eq!(held(&file.join("x.lock")), LockStatus::Unknown);
    Ok(())
}
