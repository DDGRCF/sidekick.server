//! zellij 后端：列表解析、ANSI 剥离、按键字节、输入与缺失会话映射。
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use sidekick_core::frames::{Backend as BackendKind, Key};
use sidekick_core::mux::zellij::{
    Zellij, is_zellij_missing_session, parse_list, strip_ansi, zellij_key_bytes,
};
use sidekick_core::mux::{Backend, MuxError, MuxRunner, RunOutput, StartSpec};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct ScriptedRunner {
    outputs: Mutex<VecDeque<RunOutput>>,
    seen: Mutex<Vec<Vec<String>>>,
}

impl ScriptedRunner {
    fn with(outputs: Vec<RunOutput>) -> Arc<Self> {
        Arc::new(Self {
            outputs: Mutex::new(outputs.into()),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<Vec<String>> {
        match self.seen.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl MuxRunner for ScriptedRunner {
    fn run(&self, _stdin: Option<&[u8]>, args: &[String]) -> Result<RunOutput, String> {
        {
            let mut seen = match self.seen.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            seen.push(args.to_vec());
        }
        let mut outputs = match self.outputs.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        Ok(outputs.pop_front().unwrap_or_default())
    }
}

fn ok(stdout: &[u8]) -> RunOutput {
    RunOutput {
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
        success: true,
    }
}

fn fail(stderr: &[u8]) -> RunOutput {
    RunOutput {
        stdout: Vec::new(),
        stderr: stderr.to_vec(),
        success: false,
    }
}

#[test]
fn strips_ansi_and_parses_names() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", Some("cafebabe"))?;
    let other = sidekick_core::sid::generate_sid("claude", "/w", "/root", "/", None)?;
    // `-ns` 输出：纯名字 + 一个带 ANSI 的行 + 已退出。
    let raw = format!(
        "\x1b[32m{sid}\x1b[0m\n{other} [Created 2m ago]\nold-one (EXITED - 1h)\nnot-a-sid\n"
    );
    let sessions = parse_list(raw.as_bytes());
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    assert_eq!(sessions[0].id, sid);
    assert_eq!(sessions[0].tool, "codex");
    assert_eq!(sessions[0].instance_id, "cafebabe");
    assert_eq!(sessions[0].backend, BackendKind::Zellij);
    assert_eq!(sessions[1].id, other);
    assert_eq!(sessions[1].instance_id, "");

    assert_eq!(strip_ansi("\x1b[1m粗体\x1b[0m"), "粗体");
    assert_eq!(strip_ansi("no escapes"), "no escapes");
    assert!(is_zellij_missing_session(b"No session found"));
    assert!(is_zellij_missing_session(b"session not found"));
    assert!(is_zellij_missing_session(b"no active session"));
    assert!(!is_zellij_missing_session(b"boom"));
    Ok(())
}

#[test]
fn key_byte_sequences() -> TResult {
    assert_eq!(zellij_key_bytes(Key::Enter)?, &[13]);
    assert_eq!(zellij_key_bytes(Key::Escape)?, &[27]);
    assert_eq!(zellij_key_bytes(Key::ShiftTab)?, &[27, 91, 90]);
    assert_eq!(zellij_key_bytes(Key::Up)?, &[27, 91, 65]);
    assert_eq!(zellij_key_bytes(Key::CtrlC)?, &[3]);
    let error = zellij_key_bytes(Key::Unspecified).err().ok_or("应拒绝")?;
    assert!(matches!(error, MuxError::InvalidKey(_)));
    Ok(())
}

#[test]
fn list_and_fallback_paths() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", None)?;
    // `-ns` 失败但不是「无会话」 → 回落普通 list-sessions。
    let runner = ScriptedRunner::with(vec![
        fail(b"unknown flag -ns"),
        ok(format!("{sid} [Created 1m ago]\n").as_bytes()),
    ]);
    let zellij = Zellij::new(runner.clone());
    let sessions = zellij.list()?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, sid);
    assert_eq!(runner.calls()[1], vec!["zellij", "list-sessions"]);

    // 「无活动会话」→ 空列表。
    let runner = ScriptedRunner::with(vec![fail(b"no active zellij sessions")]);
    let zellij = Zellij::new(runner);
    assert!(zellij.list()?.is_empty());

    // 两种情况都失败 → 空列表（不报错）。
    let runner = ScriptedRunner::with(vec![fail(b"boom"), fail(b"boom")]);
    let zellij = Zellij::new(runner);
    assert!(zellij.list()?.is_empty());
    Ok(())
}

#[test]
fn start_is_unsupported() {
    let runner = ScriptedRunner::with(vec![]);
    let zellij = Zellij::new(runner);
    assert_eq!(
        zellij.start(&StartSpec::default()).err(),
        Some(MuxError::Unsupported)
    );
    assert_eq!(zellij.name(), "zellij");
    assert_eq!(zellij.bin(), "zellij");
}

#[test]
fn capture_and_stop_map_errors() -> TResult {
    let runner = ScriptedRunner::with(vec![ok(b"screen\n")]);
    let zellij = Zellij::new(runner.clone());
    let capture = zellij.capture("sid", 0)?;
    assert_eq!(capture.ansi, b"screen\n".to_vec());
    assert_eq!(
        runner.calls()[0],
        vec!["zellij", "-s", "sid", "action", "dump-screen", "-f"]
    );

    let runner = ScriptedRunner::with(vec![fail(b"session not found"), fail(b"session not found")]);
    let zellij = Zellij::new(runner);
    assert_eq!(zellij.capture("sid", 0).err(), Some(MuxError::NotFound));
    assert_eq!(zellij.stop("sid").err(), Some(MuxError::NotFound));

    let runner = ScriptedRunner::with(vec![ok(b"")]);
    let zellij = Zellij::new(runner.clone());
    zellij.stop("sid")?;
    assert_eq!(runner.calls()[0], vec!["zellij", "kill-session", "sid"]);
    Ok(())
}

#[test]
fn input_types_text_and_submits() -> TResult {
    let runner = ScriptedRunner::with(vec![ok(b""), ok(b"")]);
    let zellij = Zellij::new(runner.clone());
    zellij.input("sid", "你好", true, false)?;
    let calls = runner.calls();
    assert_eq!(
        calls[0],
        vec!["zellij", "-s", "sid", "action", "write-chars", "你好"]
    );
    assert_eq!(
        calls[1],
        vec!["zellij", "-s", "sid", "action", "write", "13"]
    );

    // 未知会话（stderr 有内容但退出码 0）也要报 NotFound。
    let runner = ScriptedRunner::with(vec![RunOutput {
        stdout: Vec::new(),
        stderr: b"session not found".to_vec(),
        success: true,
    }]);
    let zellij = Zellij::new(runner);
    assert_eq!(
        zellij.input("sid", "x", false, false).err(),
        Some(MuxError::NotFound)
    );
    Ok(())
}

#[test]
fn keys_are_written_one_invocation_each() -> TResult {
    let runner = ScriptedRunner::with(vec![ok(b""), ok(b""), ok(b"")]);
    let zellij = Zellij::new(runner.clone());
    zellij.keys("sid", &[Key::Down, Key::Down, Key::Enter])?;
    let calls = runner.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].last().map(String::as_str), Some("66"));
    assert_eq!(calls[2].last().map(String::as_str), Some("13"));

    // 非法按键在发送前被拒绝。
    let runner = ScriptedRunner::with(vec![ok(b"")]);
    let zellij = Zellij::new(runner.clone());
    assert!(zellij.keys("sid", &[Key::Unspecified]).is_err());
    assert!(runner.calls().is_empty());
    Ok(())
}
