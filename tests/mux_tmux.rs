//! tmux 后端：输出解析、参数拼装与错误映射（全部走假 runner，无需 tmux）。
#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use sidekick_core::frames::Key;
use sidekick_core::mux::tmux::{
    Tmux, exact_target, is_missing_session_err, is_no_server_err, parse_list, parse_pane_info,
    tmux_key_name,
};
use sidekick_core::mux::{Backend, MuxError, MuxRunner, RunOutput, StartSpec};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 按队列回放的假 runner，并记录收到的参数。
#[derive(Default)]
struct ScriptedRunner {
    outputs: Mutex<VecDeque<RunOutput>>,
    seen: Mutex<Vec<Vec<String>>>,
    stdin: Mutex<Vec<Vec<u8>>>,
}

impl ScriptedRunner {
    fn with(outputs: Vec<RunOutput>) -> Arc<Self> {
        Arc::new(Self {
            outputs: Mutex::new(outputs.into()),
            seen: Mutex::new(Vec::new()),
            stdin: Mutex::new(Vec::new()),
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
    fn run(&self, stdin: Option<&[u8]>, args: &[String]) -> Result<RunOutput, String> {
        {
            let mut seen = match self.seen.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            seen.push(args.to_vec());
        }
        {
            let mut payloads = match self.stdin.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            payloads.push(stdin.map(<[u8]>::to_vec).unwrap_or_default());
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

#[test]
fn parses_session_list_with_pane_metadata() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", Some("deadbeef"))?;
    let other = sidekick_core::sid::generate_sid("claude", "/repo2", "/root", "/", None)?;
    let sessions = format!("{sid}:2:1700000000:3\n{other}:0:1700000100:1\nnot-a-sid:0:0:1\n");
    let panes = format!("{sid}:%1:4242:0:/repo:lab\n{other}:%2:5252:1:/repo2\n");
    let parsed = parse_list(sessions.as_bytes(), Some(panes.as_bytes()));
    assert_eq!(parsed.len(), 2, "非法 SID 应被跳过");
    assert_eq!(parsed[0].id, sid);
    assert_eq!(parsed[0].tool, "codex");
    assert_eq!(parsed[0].instance_id, "deadbeef");
    assert!(parsed[0].attached_locally);
    assert_eq!(parsed[0].attached_count, 2);
    assert_eq!(parsed[0].last_activity_unix_ms, 1_700_000_000_000);
    assert_eq!(parsed[0].windows, 3);
    assert_eq!(parsed[0].pane_id, "%1");
    assert_eq!(parsed[0].pane_pid, 4242);
    assert_eq!(parsed[0].cwd, "/repo:lab");
    assert!(!parsed[0].dead);
    assert_eq!(parsed[1].instance_id, "");
    assert!(parsed[1].dead, "pane_dead=1 应标记为 dead");
    assert!(!parsed[1].attached_locally);

    // 没有 pane 输出时字段为空。
    let parsed = parse_list(sessions.as_bytes(), None);
    assert!(parsed[0].cwd.is_empty());
    assert_eq!(parsed[0].pane_pid, 0);
    Ok(())
}

#[test]
fn parses_pane_info_and_error_markers() -> TResult {
    assert_eq!(parse_pane_info(b"120:40:3\n"), (120, 40, 3));
    assert_eq!(parse_pane_info(b"bad"), (0, 0, 0));
    assert!(is_no_server_err(b"no server running on /tmp/tmux"));
    assert!(is_no_server_err(b"error connecting to /tmp/tmux"));
    assert!(is_missing_session_err(b"can't find session: x"));
    assert!(is_missing_session_err(b"no server running on /tmp"));
    assert!(!is_missing_session_err(b"other error"));
    assert_eq!(exact_target("abc"), "=abc");
    Ok(())
}

#[test]
fn maps_allowed_keys_only() -> TResult {
    assert_eq!(tmux_key_name(Key::Enter).ok(), Some("Enter".to_owned()));
    assert_eq!(tmux_key_name(Key::ShiftTab).ok(), Some("BTab".to_owned()));
    assert_eq!(tmux_key_name(Key::CtrlD).ok(), Some("C-d".to_owned()));
    let error = tmux_key_name(Key::Unspecified).err().ok_or("应拒绝")?;
    assert!(matches!(error, MuxError::InvalidKey(_)));
    Ok(())
}

#[test]
fn lists_sessions_and_treats_no_server_as_empty() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", None)?;
    let sessions = format!("{sid}:0:1000:1\n");
    let runner = ScriptedRunner::with(vec![
        ok(sessions.as_bytes()),
        ok(format!("{sid}:%9:42:0:/repo\n").as_bytes()),
    ]);
    let tmux = Tmux::new("", runner.clone());
    let listed = tmux.list()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].pane_id, "%9");
    assert_eq!(listed[0].backend, sidekick_core::frames::Backend::Tmux);
    // base_args 无 socket 时只有程序名。
    let calls = runner.calls();
    assert_eq!(calls[0].first().map(String::as_str), Some("tmux"));
    assert_eq!(calls[0][1], "list-sessions");

    // 没有服务器 → 空列表，不报错。
    let runner = ScriptedRunner::with(vec![RunOutput {
        stdout: Vec::new(),
        stderr: b"no server running on /tmp/tmux".to_vec(),
        success: false,
    }]);
    let tmux = Tmux::new("", runner);
    assert!(tmux.list()?.is_empty());
    Ok(())
}

#[test]
fn capture_queries_pane_and_size() -> TResult {
    let runner = ScriptedRunner::with(vec![
        ok(b"%5\n"),
        ok(b"frame one\nframe two\n"),
        ok(b"100:30:2:7\n"),
    ]);
    let tmux = Tmux::new("sock", runner.clone());
    let capture = tmux.capture("sid", 500)?;
    assert_eq!(capture.ansi, b"frame one\nframe two\n".to_vec());
    assert_eq!((capture.cols, capture.rows), (100, 30));
    assert_eq!((capture.cursor_row, capture.cursor_col), (2, 7));
    // 命令里带了 lines 与 -e。
    let calls = runner.calls();
    assert_eq!(calls[1][1], "-L");
    assert_eq!(calls[1][2], "sock");
    assert!(calls[1].iter().any(|arg| arg == "-500"));
    assert!(calls[1].iter().any(|arg| arg == "-e"));
    Ok(())
}

#[test]
fn capture_missing_session_maps_to_not_found() {
    let runner = ScriptedRunner::with(vec![RunOutput {
        stdout: Vec::new(),
        stderr: b"can't find session: =sid".to_vec(),
        success: false,
    }]);
    let tmux = Tmux::new("", runner);
    assert_eq!(tmux.capture("sid", 0).err(), Some(MuxError::NotFound));
}

#[test]
fn start_builds_new_session_invocation() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", Some("abcd1234"))?;
    let runner = ScriptedRunner::with(vec![
        ok(b""), // new-session
        ok(b""), // set-option status
        ok(b""), // set-option detach
        ok(b""), // set-option mouse
        ok(format!("{sid}:1:1000:1\n").as_bytes()),
        ok(format!("{sid}:%1:7:0:/repo\n").as_bytes()),
    ]);
    let tmux = Tmux::new("", runner.clone());
    let session = tmux.start(&StartSpec {
        sid: sid.clone(),
        cwd: "/repo".to_owned(),
        cmd: vec!["codex".to_owned(), "resume".to_owned(), "c1".to_owned()],
        env: vec![
            ("KEEP".to_owned(), Some("1".to_owned())),
            ("DROP".to_owned(), None),
        ],
        mux_focus: false,
        cols: 120,
        rows: 40,
    })?;
    assert_eq!(session.id, sid);

    let first = &runner.calls()[0];
    let joined = first.join(" ");
    assert!(joined.contains("new-session -d -s"), "{joined}");
    assert!(joined.contains("-c /repo"), "{joined}");
    assert!(joined.contains("-x 120 -y 40"), "{joined}");
    // 环境变量按名字排序：DROP 先作为 -u，KEEP 作为 -e。
    assert!(joined.contains("env -u DROP"), "{joined}");
    assert!(joined.contains("-e KEEP=1"), "{joined}");
    assert!(joined.ends_with("codex resume c1"), "{joined}");
    Ok(())
}

#[test]
fn input_pastes_and_submits() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", None)?;
    let runner = ScriptedRunner::with(vec![
        ok(b"%3\n"), // list-panes
        ok(b""),     // load-buffer
        ok(b""),     // paste-buffer
        ok(b""),     // send-keys Enter
    ]);
    let tmux = Tmux::new("", runner.clone());
    tmux.input(&sid, "你好", true, false)?;
    let calls = runner.calls();
    assert_eq!(calls[1][1], "load-buffer");
    assert_eq!(calls[1][2], "-b");
    assert_eq!(calls[1][3], "sidekick-3");
    // stdin 带正文。
    let payloads = match runner.stdin.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert_eq!(payloads[1], "你好".as_bytes().to_vec());
    assert!(calls[2].iter().any(|arg| arg == "paste-buffer"));
    assert_eq!(calls[3][1], "send-keys");
    assert_eq!(calls[3].last().map(String::as_str), Some("Enter"));
    Ok(())
}

#[test]
fn keys_send_navigation_then_enter() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", None)?;
    let runner = ScriptedRunner::with(vec![
        ok(b"%4\n"), // list-panes
        ok(b""),     // send-keys Down Down
        ok(b""),     // send-keys Enter
    ]);
    let tmux = Tmux::new("", runner.clone());
    tmux.keys(&sid, &[Key::Down, Key::Down, Key::Enter])?;
    let calls = runner.calls();
    assert_eq!(calls[1][1], "send-keys");
    assert!(calls[1].ends_with(&["Down".to_owned(), "Down".to_owned()]));
    assert_eq!(calls[2].last().map(String::as_str), Some("Enter"));
    Ok(())
}

#[test]
fn stop_and_misc_commands() -> TResult {
    let runner = ScriptedRunner::with(vec![
        ok(b""),           // resize-window
        ok(b""),           // refresh-client
        ok(b""),           // set-option mouse
        ok(b""),           // kill-session
        ok(b"120:40:2\n"), // display-message
    ]);
    let tmux = Tmux::new("s", runner.clone());
    tmux.resize_window("sid", 100, 30)?;
    tmux.refresh_client("sid")?;
    tmux.enable_mouse("sid");
    tmux.stop("sid")?;
    assert_eq!(tmux.pane_info("sid")?, (120, 40, 2));
    let attach = tmux.attach_args("sid");
    assert_eq!(
        attach,
        vec!["tmux", "-L", "s", "attach-session", "-t", "=sid"]
    );
    assert_eq!(tmux.binary_path(), "tmux");
    assert_eq!(tmux.name(), "tmux");
    Ok(())
}

#[test]
fn start_rejects_dead_or_missing_session() -> TResult {
    let sid = sidekick_core::sid::generate_sid("codex", "/repo", "/root", "/", Some("abcd1234"))?;
    for exists in [false, true] {
        let sessions = if exists {
            format!("{sid}:1:1000:1\n")
        } else {
            String::new()
        };
        let tmux = Tmux::new(
            "",
            ScriptedRunner::with(vec![
                ok(b""),
                ok(b""),
                ok(b""),
                ok(b""),
                ok(sessions.as_bytes()),
                ok(format!("{sid}:%1:7:1:/repo\n").as_bytes()),
            ]),
        );
        let result = tmux.start(&StartSpec {
            sid: sid.clone(),
            cwd: "/repo".to_owned(),
            cmd: vec!["codex".to_owned()],
            ..Default::default()
        });
        assert!(
            matches!(result, Err(MuxError::Failed(_))),
            "已退出的工具不能报告启动成功"
        );
    }
    Ok(())
}
