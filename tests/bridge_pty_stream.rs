//! PTY 流：尺寸夹取、环境整理、shell 解析、写入合并、resize 决策与真实 PTY。
#![forbid(unsafe_code)]

use std::path::Path;
use std::time::{Duration, Instant};

use sidekick_core::bridge::pty_stream::{
    MAX_PTY_COLS, MAX_PTY_ROWS, MAX_PTY_WRITE_BYTES, MIN_PTY_COLS, MIN_PTY_ROWS, PtyAttachCounts,
    PtyAttachment, PtyWriteCoalescer, clamp_pty_dimensions, pty_attach_env, resolve_default_shell,
    resolve_resize, short_dir_label,
};
use sidekick_core::frames::ErrorCode;

type TResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn clamps_dimensions() {
    assert_eq!(clamp_pty_dimensions(0, 0), (80, 24));
    assert_eq!(clamp_pty_dimensions(1, 1), (MIN_PTY_COLS, MIN_PTY_ROWS));
    assert_eq!(
        clamp_pty_dimensions(10_000, 10_000),
        (MAX_PTY_COLS, MAX_PTY_ROWS)
    );
    assert_eq!(clamp_pty_dimensions(120, 40), (120, 40));
}

#[test]
fn cleans_terminal_env() {
    let base = vec![
        ("TERM".to_owned(), "dumb".to_owned()),
        ("COLORTERM".to_owned(), "false".to_owned()),
        ("TMUX".to_owned(), "/tmp/tmux".to_owned()),
        ("TMUX_PANE".to_owned(), "%1".to_owned()),
        ("LANG".to_owned(), "en_US.UTF-8".to_owned()),
        ("PATH".to_owned(), "/usr/bin".to_owned()),
    ];
    let env = pty_attach_env(&base);
    let keys: Vec<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
    assert!(!keys.contains(&"TMUX"));
    assert!(!keys.contains(&"TMUX_PANE"));
    assert_eq!(
        env.iter()
            .find(|(key, _)| key == "TERM")
            .map(|(_, value)| value.clone()),
        Some("xterm-256color".to_owned())
    );
    assert_eq!(
        env.iter()
            .find(|(key, _)| key == "COLORTERM")
            .map(|(_, value)| value.clone()),
        Some("truecolor".to_owned())
    );
    // 已有 UTF-8 LANG 时不重复添加。
    assert_eq!(keys.iter().filter(|key| **key == "LANG").count(), 1);

    // 没有 UTF-8 LANG 时补 C.UTF-8（基线保留原值再追加，后者生效）。
    let env = pty_attach_env(&[("LANG".to_owned(), "C".to_owned())]);
    let langs: Vec<String> = env
        .iter()
        .filter(|(key, _)| key == "LANG")
        .map(|(_, value)| value.clone())
        .collect();
    assert_eq!(langs, vec!["C".to_owned(), "C.UTF-8".to_owned()]);
}

#[test]
fn resolves_shell_fallbacks() {
    let exists = |path: &str| path == "/bin/bash";
    assert_eq!(
        resolve_default_shell(Some("/usr/bin/fish"), exists),
        "/bin/bash",
        "$SHELL 不存在时回落"
    );
    assert_eq!(
        resolve_default_shell(Some("/bin/bash"), exists),
        "/bin/bash"
    );
    assert_eq!(resolve_default_shell(None, |_| false), "/bin/sh");
}

#[test]
fn short_labels() {
    assert_eq!(short_dir_label("/home/me/repo/"), "repo");
    assert_eq!(short_dir_label("  "), "~");
    // 基线把 "/" 裁成空串后回退 "~"。
    assert_eq!(short_dir_label("/"), "~");
    assert_eq!(short_dir_label("repo"), "repo");
}

#[test]
fn attach_counters_zero_out() {
    let counts = PtyAttachCounts::new();
    counts.add("sid", 1);
    counts.add("sid", 1);
    assert_eq!(counts.get("sid"), 2);
    assert_eq!(counts.tracked(), 1);
    counts.add("sid", -3);
    assert_eq!(counts.get("sid"), 0);
    assert_eq!(counts.tracked(), 0, "归零后应移除条目");
}

#[test]
fn resize_prefers_desktop_pane_when_attached() {
    // 桌面端连着且未强制：跟随桌面窗格尺寸。
    let decision = resolve_resize(50, 20, 180, 50, 2, 1, false);
    assert_eq!((decision.cols, decision.rows), (180, 50));
    assert!(decision.desktop_attached);

    // 强制：用手机请求的尺寸（仍夹取）。
    let decision = resolve_resize(50, 20, 180, 50, 2, 1, true);
    assert_eq!((decision.cols, decision.rows), (50, 20));
    assert!(decision.desktop_attached);

    // 只有远程客户端：用手机尺寸。
    let decision = resolve_resize(0, 0, 180, 50, 1, 1, false);
    assert_eq!((decision.cols, decision.rows), (80, 24));
    assert!(!decision.desktop_attached);
}

#[test]
fn coalescer_batches_small_writes() -> TResult {
    let mut coalescer = PtyWriteCoalescer::with_limits(Duration::from_millis(12), 8, 64);
    let start = Instant::now();
    assert!(coalescer.push(b"ab", start)?.is_none());
    assert_eq!(coalescer.pending_len(), 2);
    // 达到阈值立即冲刷。
    let flushed = coalescer.push(b"cdefgh", start)?.ok_or("应冲刷")?;
    assert_eq!(flushed, b"abcdefgh".to_vec());
    assert_eq!(coalescer.pending_len(), 0);
    // 时间到期冲刷。
    assert!(coalescer.push(b"x", start)?.is_none());
    assert!(
        coalescer
            .flush_if_due(start + Duration::from_millis(5))
            .is_none()
    );
    let due = coalescer
        .flush_if_due(start + Duration::from_millis(20))
        .ok_or("应到期冲刷")?;
    assert_eq!(due, b"x".to_vec());
    // 强制冲刷与超限。
    assert!(coalescer.push(b"yz", start)?.is_none());
    assert_eq!(coalescer.flush().map(|data| data.len()), Some(2));
    let error = coalescer
        .push(&vec![0u8; MAX_PTY_WRITE_BYTES + 1], start)
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    Ok(())
}

#[test]
fn real_pty_runs_child_and_resizes() -> TResult {
    // 没有 setsid 的环境（极少见）直接跳过，避免误报。
    if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
        return Ok(());
    }
    let env = pty_attach_env(&[]);
    let attachment = PtyAttachment::open(
        "/bin/sh",
        &["-c".to_owned(), "stty size; echo ready; sleep 5".to_owned()],
        Path::new("/tmp"),
        &env,
        100,
        30,
    )?;
    assert!(attachment.slave_path().starts_with("/dev/pts/"));

    // 第一次 resize 之后内核尺寸应符合请求。
    let decision = resolve_resize(120, 40, 0, 0, 1, 0, true);
    assert!(attachment.resize(decision)?);
    assert_eq!(attachment.kernel_size(), Some((120, 40)));

    // 读取子进程输出：`stty size` 应报告新的行列。
    let mut collected = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buffer = [0u8; 4096];
    while Instant::now() < deadline && !collected.windows(5).any(|w| w == b"ready") {
        match attachment.read_chunk(&mut buffer) {
            Ok(Some(0)) => continue,
            Ok(Some(read)) => collected.extend_from_slice(&buffer[..read]),
            Ok(None) => break,
            Err(error) => return Err(error.to_string().into()),
        }
    }
    let text = String::from_utf8_lossy(&collected);
    assert!(text.contains("40 120"), "stty size 输出：{text:?}");
    assert!(text.contains("ready"));

    // 写入一个换行，再关闭（关闭应幂等且及时）。
    attachment.write(b"\n")?;
    let start = Instant::now();
    attachment.close();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(attachment.is_closed());
    // 关闭后写入/读取报错。
    assert!(attachment.write(b"x").is_err());
    Ok(())
}

#[test]
fn write_limit_is_enforced_without_pty() -> TResult {
    let env = pty_attach_env(&[]);
    if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
        return Ok(());
    }
    let attachment = PtyAttachment::open(
        "/bin/sh",
        &["-c".to_owned(), "sleep 5".to_owned()],
        Path::new("/tmp"),
        &env,
        80,
        24,
    )?;
    let error = attachment
        .write(&vec![0u8; MAX_PTY_WRITE_BYTES + 1])
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    // 空写入是空操作。
    assert!(attachment.write(b"").is_ok());
    attachment.close();
    assert_eq!(attachment.meta(), (80, 24, false));
    Ok(())
}

#[test]
fn reading_after_close_returns_none() -> TResult {
    let env = pty_attach_env(&[]);
    if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
        return Ok(());
    }
    let attachment = PtyAttachment::open(
        "/bin/sh",
        &["-c".to_owned(), "echo hi".to_owned()],
        Path::new("/tmp"),
        &env,
        80,
        24,
    )?;
    // 先读一点，确保子进程跑起来。
    let mut buffer = [0u8; 64];
    let _ = attachment.read_chunk(&mut buffer)?;
    attachment.close();
    assert!(attachment.read_chunk(&mut buffer)?.is_none());
    Ok(())
}
