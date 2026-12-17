//! HTTP/1.1 请求响应与 WebSocket 帧/握手。
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use sidekick_core::net::http::{HttpRequest, HttpResponse, read_request, write_response};
#[path = "support/ws.rs"]
mod ws;
use ws::{Opcode, WsFrame, accept_key, decode_frame, encode_frame};

use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    protocol::{CloseFrame, Role, frame::coding::CloseCode},
};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn parses_request_and_query() -> TResult {
    let raw = "POST /api/device?x=1&y&z= HTTP/1.1\r\nHost: relay\r\nContent-Length: 5\r\nX-Custom: 值\r\n\r\nhello";
    let request = HttpRequest::parse(raw.as_bytes());
    let Some(request) = request else {
        return Err("应能解析".into());
    };
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/device");
    assert_eq!(request.query, "x=1&y&z=");
    assert_eq!(request.header("Host"), Some("relay"));
    assert_eq!(request.header("x-custom"), Some("值"));
    assert_eq!(request.header("missing"), None);
    assert_eq!(request.body, b"hello");
    assert_eq!(
        request.query_params(),
        vec![
            ("x".to_owned(), "1".to_owned()),
            ("y".to_owned(), String::new()),
            ("z".to_owned(), String::new()),
        ]
    );
    // 无查询串与无正文。
    let Some(simple) = HttpRequest::parse(b"GET /health HTTP/1.1\r\n\r\n") else {
        return Err("应能解析".into());
    };
    assert_eq!(simple.query, "");
    assert!(simple.query_params().is_empty());
    assert!(simple.body.is_empty());
    assert!(HttpRequest::parse(b"bad").is_none());
    Ok(())
}

#[test]
fn renders_responses() -> TResult {
    let response = match HttpResponse::json(200, &serde_json::json!({"ok": true})) {
        Ok(response) => response,
        Err(error) => return Err(error.to_string().into()),
    };
    let text = String::from_utf8_lossy(&response.render()).to_string();
    assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(text.contains("Content-Type: application/json\r\n"));
    assert!(text.contains("Content-Length: 11\r\n"));
    assert!(text.ends_with("{\"ok\":true}"));

    let plain = HttpResponse::text(404, "nope");
    let rendered = String::from_utf8_lossy(&plain.render()).to_string();
    assert!(rendered.starts_with("HTTP/1.1 404 Not Found\r\n"));
    assert!(rendered.contains("text/plain; charset=utf-8"));
    assert!(rendered.ends_with("nope"));

    // 101 升级响应只发 Upgrade 头：不补 Content-Type/Content-Length（RFC 6455）。
    let empty = HttpResponse {
        status: 101,
        headers: vec![("Upgrade".to_owned(), "websocket".to_owned())],
        body: Vec::new(),
    };
    let rendered = String::from_utf8_lossy(&empty.render()).to_string();
    assert!(rendered.starts_with("HTTP/1.1 101 Switching Protocols\r\n"));
    assert!(rendered.contains("Upgrade: websocket\r\n"));
    assert!(!rendered.contains("application/octet-stream"));
    assert!(!rendered.contains("Content-Length"));
    assert!(rendered.ends_with("\r\n\r\n"));
    Ok(())
}

#[test]
fn reads_request_over_tcp() -> TResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let handle = std::thread::spawn(move || -> Result<HttpRequest, String> {
        let (mut stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let request = read_request(&mut stream).map_err(|error| error.to_string())?;
        let response = HttpResponse::text(200, "ok");
        write_response(&mut stream, &response).map_err(|error| error.to_string())?;
        Ok(request)
    });

    let mut client = TcpStream::connect(address)?;
    client.write_all(b"POST /submit HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\nbody")?;
    client.flush()?;
    let mut response = Vec::new();
    client.read_to_end(&mut response)?;
    let request = handle
        .join()
        .map_err(|_| "线程异常")?
        .map_err(|error| error.to_string())?;
    assert_eq!(request.path, "/submit");
    assert_eq!(request.body, b"body");
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(text.starts_with("HTTP/1.1 200 OK"));
    assert!(text.ends_with("ok"));
    Ok(())
}

#[test]
fn computes_accept_key() {
    // RFC 6455 示例。
    assert_eq!(
        accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
    // 不同 key 结果不同。
    assert_ne!(accept_key("abc"), accept_key("abd"));
}

#[test]
fn frame_roundtrip_all_lengths() -> TResult {
    for length in [0usize, 1, 125, 126, 1000, 65_535, 70_000] {
        let payload: Vec<u8> = (0..length).map(|index| (index % 251) as u8).collect();
        let frame = WsFrame {
            fin: true,
            opcode: Opcode::Binary,
            payload: payload.clone(),
        };
        // 服务端→客户端：不掩码。
        let encoded = encode_frame(&frame, None);
        let Some((decoded, consumed)) = decode_frame(&encoded, false) else {
            return Err(format!("应能解出 {length} 字节帧").into());
        };
        assert_eq!(decoded, frame);
        assert_eq!(consumed, encoded.len());

        // 客户端→服务端：掩码。
        let masked = encode_frame(&frame, Some([0x12, 0x34, 0x56, 0x78]));
        assert_eq!(masked[1] & 0x80, 0x80);
        let Some((decoded, consumed)) = decode_frame(&masked, true) else {
            return Err(format!("应能解出掩码帧 {length}").into());
        };
        assert_eq!(decoded.payload, payload);
        assert_eq!(consumed, masked.len());
    }
    Ok(())
}

#[test]
fn frame_edge_cases() {
    // 缓冲不足返回 None。
    let frame = WsFrame {
        fin: true,
        opcode: Opcode::Text,
        payload: b"hello".to_vec(),
    };
    let encoded = encode_frame(&frame, Some([1, 2, 3, 4]));
    for cut in 0..encoded.len() {
        assert!(decode_frame(&encoded[..cut], true).is_none());
    }
    // 掩码位不符期望时拒绝。
    assert!(decode_frame(&encoded, false).is_none());
    let unmasked = encode_frame(&frame, None);
    assert!(decode_frame(&unmasked, true).is_none());
    // fin=false 与续帧操作码。
    let partial = WsFrame {
        fin: false,
        opcode: Opcode::Continuation,
        payload: b"x".to_vec(),
    };
    let encoded = encode_frame(&partial, None);
    let Some((decoded, _)) = decode_frame(&encoded, false) else {
        return;
    };
    assert!(!decoded.fin);
    assert_eq!(decoded.opcode, Opcode::Continuation);
    // 保留操作码无法解析。
    assert!(Opcode::from_u8(0x3).is_none());
    assert_eq!(Opcode::Close.as_u8(), 0x8);
}

#[test]
fn ws_stream_echo_and_close() -> TResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> Result<Vec<(Opcode, Vec<u8>)>, String> {
        let (stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let mut ws = WebSocket::from_raw_socket(stream, Role::Server, None);
        let mut seen = Vec::new();
        while seen.len() < 2 {
            match ws.read().map_err(|e| e.to_string())? {
                Message::Text(text) => {
                    seen.push((Opcode::Text, text.as_bytes().to_vec()));
                    if seen.len() == 1 {
                        ws.send(Message::Text("echo".into()))
                            .map_err(|e| e.to_string())?;
                    }
                }
                Message::Ping(_) => {}
                _ => return Err("unexpected message".into()),
            }
        }
        ws.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "bye".into(),
        }))
        .map_err(|e| e.to_string())?;
        Ok(seen)
    });

    let mut client = TcpStream::connect(address)?;
    let text = encode_frame(
        &WsFrame {
            fin: true,
            opcode: Opcode::Text,
            payload: b"hello".to_vec(),
        },
        Some([9, 8, 7, 6]),
    );
    client.write_all(&text)?;
    client.write_all(&encode_frame(
        &WsFrame {
            fin: true,
            opcode: Opcode::Ping,
            payload: b"p".to_vec(),
        },
        Some([1, 1, 1, 1]),
    ))?;
    client.write_all(&encode_frame(
        &WsFrame {
            fin: false,
            opcode: Opcode::Text,
            payload: b"par".to_vec(),
        },
        Some([2, 2, 2, 2]),
    ))?;
    client.write_all(&encode_frame(
        &WsFrame {
            fin: true,
            opcode: Opcode::Continuation,
            payload: b"ts".to_vec(),
        },
        Some([3, 3, 3, 3]),
    ))?;
    client.flush()?;

    // 读回：pong、echo、close。
    let mut pending = Vec::new();
    let mut frames = Vec::new();
    let mut chunk = [0u8; 512];
    while frames.len() < 3 {
        let read = client.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        pending.extend_from_slice(&chunk[..read]);
        while let Some((frame, consumed)) = decode_frame(&pending, false) {
            pending.drain(..consumed);
            frames.push(frame);
        }
    }
    let seen = server
        .join()
        .map_err(|_| "线程异常")?
        .map_err(|e| e.to_string())?;
    assert_eq!(
        seen,
        vec![
            (Opcode::Text, b"hello".to_vec()),
            (Opcode::Text, b"parts".to_vec())
        ]
    );
    // 顺序：先回显，再应答心跳，最后关闭。
    assert_eq!(frames[0].opcode, Opcode::Text);
    assert_eq!(frames[0].payload, b"echo");
    assert_eq!(frames[1].opcode, Opcode::Pong);
    assert_eq!(frames[1].payload, b"p");
    assert_eq!(frames[2].opcode, Opcode::Close);
    assert_eq!(&frames[2].payload[..2], &1000u16.to_be_bytes());
    assert_eq!(&frames[2].payload[2..], b"bye");
    Ok(())
}

#[test]
fn ws_stream_handles_client_close() -> TResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> Result<(Opcode, usize), String> {
        let (stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let mut ws = WebSocket::from_raw_socket(stream, Role::Server, None);
        let Message::Close(Some(close)) = ws.read().map_err(|e| e.to_string())? else {
            return Err("missing close".into());
        };
        assert_eq!(close.code, CloseCode::Normal);
        Ok((Opcode::Close, 2 + close.reason.len()))
    });
    let mut client = TcpStream::connect(address)?;
    let close = encode_frame(
        &WsFrame {
            fin: true,
            opcode: Opcode::Close,
            payload: 1000u16.to_be_bytes().to_vec(),
        },
        Some([4, 4, 4, 4]),
    );
    client.write_all(&close)?;
    client.flush()?;
    let (opcode, length) = server
        .join()
        .map_err(|_| "线程异常")?
        .map_err(|e| e.to_string())?;
    assert_eq!(opcode, Opcode::Close);
    assert_eq!(length, 2);
    // 连接断开后读取返回错误。
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let server = std::thread::spawn(move || -> Result<(), String> {
        let (stream, _) = listener.accept().map_err(|error| error.to_string())?;
        let mut ws = WebSocket::from_raw_socket(stream, Role::Server, None);
        ws.read().map_err(|error| error.to_string())?;
        Ok(())
    });
    let client = TcpStream::connect(address)?;
    drop(client);
    assert!(server.join().map_err(|_| "线程异常")?.is_err());
    Ok(())
}
