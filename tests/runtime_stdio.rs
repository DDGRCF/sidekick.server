//! 子进程封装：写行读取、进程组终止（含孙进程）、重复关闭。
#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

use sidekick_core::runtime::ChildProcess;
use sidekick_core::runtime::standard::StdChild;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn env() -> Vec<(String, String)> {
    vec![("LC_ALL".to_owned(), "C".to_owned())]
}

#[test]
fn echoes_lines_through_pipes() -> TResult {
    let mut child = StdChild::spawn("cat", &[], "/tmp", &env())?;
    let mut stdout = child.take_stdout().ok_or("应能取走 stdout")?;
    child.write_line("hello")?;
    let mut first = String::new();
    stdout.read_line(&mut first)?;
    assert_eq!(first, "hello\n");
    child.write_line("世界")?;
    let mut second = String::new();
    stdout.read_line(&mut second)?;
    assert_eq!(second, "世界\n");
    // `StdChild` 的 Drop 会终止子进程（基线 close 语义）。
    drop(child);
    Ok(())
}

#[test]
fn kill_terminates_process_group_including_grandchildren() -> TResult {
    // 脚本启动一个后台 sleep 并打印它的 pid，然后等待：孙进程与父进程同组。
    let mut child = StdChild::spawn(
        "sh",
        &["-c".to_owned(), "sleep 30 & echo $!; wait".to_owned()],
        "/tmp",
        &env(),
    )?;
    let mut stdout = child.take_stdout().ok_or("应能取走 stdout")?;
    let mut line = String::new();
    stdout.read_line(&mut line)?;
    let grandchild: i32 = line.trim().parse()?;
    assert!(proc_exists(grandchild), "孙进程应先存在");

    let started = Instant::now();
    child.kill()?;
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "终止不应卡住，实际 {:?}",
        started.elapsed()
    );
    // 给内核一点时间回收。
    let deadline = Instant::now() + Duration::from_secs(2);
    while proc_exists(grandchild) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!proc_exists(grandchild), "孙进程应被同组终止");
    Ok(())
}

#[test]
fn kill_after_exit_is_idempotent() -> TResult {
    let mut child = StdChild::spawn("true", &[], "/tmp", &env())?;
    // 等它退出。
    let deadline = Instant::now() + Duration::from_secs(2);
    while child.try_exit()?.is_none() {
        assert!(Instant::now() < deadline, "true 应很快退出");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill()?;
    child.kill()?;
    assert!(child.try_exit()?.is_some());
    Ok(())
}

#[test]
fn write_after_kill_fails() -> TResult {
    let mut child = StdChild::spawn("cat", &[], "/tmp", &env())?;
    child.kill()?;
    assert!(child.write_line("x").is_err(), "关闭后写入应失败");
    Ok(())
}

#[test]
fn stderr_lines_are_collected() -> TResult {
    let mut child = StdChild::spawn(
        "sh",
        &["-c".to_owned(), "echo boom >&2; echo out".to_owned()],
        "/tmp",
        &env(),
    )?;
    let mut stdout = child.take_stdout().ok_or("应能取走 stdout")?;
    let mut out = String::new();
    BufReader::new(&mut stdout).read_line(&mut out)?;
    assert_eq!(out.trim(), "out");
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut stderr = String::new();
    while stderr.is_empty() && Instant::now() < deadline {
        if let Some(line) = child.try_stderr() {
            stderr = line;
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(stderr, "boom");
    Ok(())
}

fn proc_exists(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn stalled_stdin_has_a_deadline_and_cannot_reuse_partial_lines() -> TResult {
    let mut child = StdChild::spawn("sleep", &["12".into()], "/tmp", &env())?;
    let start = Instant::now();
    let result = child.write_line(&"x".repeat(4 << 20));
    assert!(
        start.elapsed() < Duration::from_secs(9),
        "写满管道必须在子进程自然退出前失败"
    );
    assert!(
        matches!(result, Err(sidekick_core::runtime::RuntimeError::Io(e)) if e.kind()==std::io::ErrorKind::TimedOut)
    );
    assert!(matches!(
        child.write_line("more"),
        Err(sidekick_core::runtime::RuntimeError::Closed)
    ));
    child.kill()?;
    Ok(())
}
