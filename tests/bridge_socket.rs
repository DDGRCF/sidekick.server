//! ctl socket：协议 JSON、按键解析、调用与单连接处理。
#![forbid(unsafe_code)]

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::socket::{
    CODE_INVALID_ARGUMENT, ControlRequest, ControlResponse, SocketDispatch, SocketServer,
    call_socket, handle_connection, parse_keys,
};
use sidekick_core::frames::Key;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-sock-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn request_json_matches_cli_contract() -> TResult {
    let request = ControlRequest {
        cmd: "capture".to_owned(),
        id: "sid-1".to_owned(),
        lines: 80,
        ..Default::default()
    };
    let json = serde_json::to_string(&request)?;
    assert_eq!(
        json,
        r#"{"cmd":"capture","id":"sid-1","submit":false,"lines":80,"after":0,"limit":0}"#
    );
    let decoded: ControlRequest = serde_json::from_str(&json)?;
    assert_eq!(decoded, request);

    // 响应：成功时只留 ok 与必要字段。
    let response = ControlResponse::ok();
    assert_eq!(
        serde_json::to_string(&response)?,
        r#"{"ok":true,"cols":0,"rows":0,"has_more":false,"reset":false}"#
    );
    let failure = ControlResponse::failure("FORBIDDEN", "nope");
    assert_eq!(
        serde_json::to_string(&failure)?,
        r#"{"ok":false,"code":"FORBIDDEN","error":"nope","cols":0,"rows":0,"has_more":false,"reset":false}"#
    );
    Ok(())
}

#[test]
fn key_aliases() -> TResult {
    let keys = parse_keys(&[
        "ENTER".to_owned(),
        "esc".to_owned(),
        "KEY_TAB".to_owned(),
        "btab".to_owned(),
        "c-c".to_owned(),
        "ctrl_d".to_owned(),
    ])?;
    assert_eq!(
        keys,
        vec![
            Key::Enter,
            Key::Escape,
            Key::Tab,
            Key::ShiftTab,
            Key::CtrlC,
            Key::CtrlD
        ]
    );
    assert_eq!(parse_keys(&[])?, Vec::new());
    let error = parse_keys(&["hyper".to_owned()]).err().ok_or("应拒绝")?;
    assert!(error.contains("unknown key"));
    Ok(())
}

struct EchoDispatch;

impl SocketDispatch for EchoDispatch {
    fn dispatch(&self, request: &ControlRequest) -> Option<ControlResponse> {
        match request.cmd.as_str() {
            "status" => Some(ControlResponse {
                ok: true,
                status: Some(serde_json::json!({"cmd": "status"})),
                ..Default::default()
            }),
            "keys" => match parse_keys(&request.keys) {
                Ok(keys) => Some(ControlResponse {
                    ok: true,
                    status: Some(serde_json::json!({ "count": keys.len() })),
                    ..Default::default()
                }),
                Err(error) => Some(ControlResponse::failure(CODE_INVALID_ARGUMENT, &error)),
            },
            _ => None,
        }
    }
}

#[test]
fn handles_one_request_per_connection() -> TResult {
    let input = Cursor::new(b"{\"cmd\":\"status\"}\n".to_vec());
    struct Stream {
        reader: Cursor<Vec<u8>>,
        written: Vec<u8>,
    }
    impl std::io::Read for Stream {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            self.reader.read(buffer)
        }
    }
    impl std::io::Write for Stream {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.written.extend_from_slice(buffer);
            Ok(buffer.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut stream = Stream {
        reader: Cursor::new(input.get_ref().clone()),
        written: Vec::new(),
    };
    drop(input);
    handle_connection(&mut stream, &EchoDispatch)?;
    let response: ControlResponse = serde_json::from_slice(&stream.written)?;
    assert!(response.ok);
    assert_eq!(response.status, Some(serde_json::json!({"cmd": "status"})));

    // 未知命令 → INVALID_ARGUMENT。
    let mut stream = Stream {
        reader: Cursor::new(b"{\"cmd\":\"wtf\"}\n".to_vec()),
        written: Vec::new(),
    };
    handle_connection(&mut stream, &EchoDispatch)?;
    let response: ControlResponse = serde_json::from_slice(&stream.written)?;
    assert!(!response.ok);
    assert_eq!(response.code, CODE_INVALID_ARGUMENT);
    assert!(response.error.starts_with("unknown cmd: wtf"));

    // 坏 JSON。
    let mut stream = Stream {
        reader: Cursor::new(b"not-json\n".to_vec()),
        written: Vec::new(),
    };
    handle_connection(&mut stream, &EchoDispatch)?;
    let response: ControlResponse = serde_json::from_slice(&stream.written)?;
    assert!(!response.ok);
    assert!(response.error.starts_with("decode request:"));
    Ok(())
}

#[test]
fn binds_socket_with_private_permissions() -> TResult {
    let dir = temp_dir("bind");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("bridge.sock");
    let server = SocketServer::new(&path);
    let listener = server.bind()?;
    assert!(path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    drop(listener);

    // 重新绑定会替换旧 socket。
    let listener = server.bind()?;
    drop(listener);
    assert_eq!(server.socket_path(), path.as_path());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn calls_socket_end_to_end() -> TResult {
    let dir = temp_dir("call");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("bridge.sock");
    let server = SocketServer::new(&path);
    let listener = server.bind()?;

    let handle = std::thread::spawn(move || -> Result<(), String> {
        let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
        handle_connection(&mut stream, &EchoDispatch)
    });

    let response = call_socket(
        &path,
        &ControlRequest {
            cmd: "keys".to_owned(),
            keys: vec!["enter".to_owned(), "tab".to_owned()],
            ..Default::default()
        },
    )?;
    assert!(response.ok);
    assert_eq!(response.status, Some(serde_json::json!({"count": 2})));
    handle
        .join()
        .map_err(|_| -> Box<dyn std::error::Error> { "服务线程异常".into() })?
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;

    // 不存在的 socket。
    assert!(call_socket(&dir.join("missing.sock"), &ControlRequest::default()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
