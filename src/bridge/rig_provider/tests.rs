//! 仅使用回环服务、临时目录和合成凭据，校验 Rig 的真实请求编码及 SSE 流。
use super::*;
use rig_core::message::{ToolFunction, ToolName};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::OpenOptionsExt,
};
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn explicit_models_never_change_provider_on_bad_config() -> TestResult {
    for name in [
        "deepseek",
        "openai",
        "anthropic",
        "gemini",
        "openrouter",
        "groq",
        "mistral",
    ] {
        let provider = Provider::new(&format!("{name}/test"), "fixture".into()).ok_or(name)?;
        assert_eq!(provider.origin.scheme_str(), Some("https"));
    }
    for name in [
        "not-known/id",
        "openai/",
        "deepseek/../id",
        "gemini/test?key=x",
        "openai-compatible/id",
        "pi/test",
    ] {
        assert!(Provider::new(name, "fixture".into()).is_none());
    }
    Ok(())
}

#[test]
fn key_requires_private_regular_file() -> TestResult {
    let path = std::env::temp_dir().join(format!(
        "rig-keys-{:x}",
        getrandom::u64().map_err(|_| "random")?
    ));
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)?;
    writeln!(file, "synthetic")?;
    assert!(key(&path).is_some());
    let link = path.with_extension("link");
    std::os::unix::fs::symlink(&path, &link)?;
    assert!(key(&link).is_none());
    std::fs::remove_file(link)?;
    writeln!(file, "extra")?;
    assert!(key(&path).is_none());
    file.set_len(9)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o644))?;
    assert!(key(&path).is_none());
    std::fs::remove_file(path)?;
    Ok(())
}
fn body(history: Vec<Arc<Message>>) -> Result<Prompt, Box<dyn std::error::Error>> {
    Ok(Prompt {
        input: json!({"dialogue":["test"]}),
        system: "fixture",
        tools: vec![ToolDefinition::new(
            ToolName::new("read")?,
            "read",
            json!({"type":"object"}),
        )],
        history,
    })
}

fn event(delta: Value, finish: Option<&str>) -> String {
    let payload = json!({"id":"stream1","object":"chat.completion.chunk","created":1,"model":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    format!("data: {payload}\n\n")
}

// 只有测试构建允许 127.0.0.1 明文，且仍通过真实 curl。客户端提前失败时用空连接唤醒监听者。
fn exercise(
    status: u16,
    payload: String,
    mut update: impl FnMut(&str),
) -> Result<Reply, Box<dyn std::error::Error>> {
    exchange("deepseek", status, payload, &mut update, &|| false)
}

fn exchange(
    vendor: &'static str,
    status: u16,
    payload: String,
    update: &mut impl FnMut(&str),
    cancelled: &impl Fn() -> bool,
) -> Result<Reply, Box<dyn std::error::Error>> {
    let history = super::exchange(vec![Receipt {
        call: ToolCall::from_wire(
            "call0",
            ToolFunction::new(ToolName::new("read")?, json!({"path":"a"})),
        ),
        result: json!({"error":"missing"}),
        error: true,
    }]);
    roundtrip(
        vendor,
        status,
        payload,
        &body(history.to_vec())?,
        update,
        cancelled,
    )
}

// 从工作线程直接进入正式的流式客户端，只有目的地址和响应由回环服务器提供。
pub(in crate::bridge) fn read_then_reply(
    prompt: &Prompt,
    update: &mut impl FnMut(&str),
    cancelled: &impl Fn() -> bool,
) -> Reply {
    let payload = if prompt.history.is_empty() {
        event(
            json!({"role":"assistant","tool_calls":[{"index":0,"type":"function","id":"wire-7","function":{"name":"read","arguments":r#"{"path":"sample.txt"}"#}}]}),
            None,
        ) + &event(json!({}), Some("tool_calls"))
    } else {
        event(
            json!({"role":"assistant","content":"checked locally"}),
            None,
        ) + &event(json!({}), Some("stop"))
    } + "data: [DONE]\n\n";
    roundtrip("deepseek", 200, payload, prompt, update, cancelled).map_err(|_| Failure::Invalid)?
}

pub(in crate::bridge) fn status_reply(
    prompt: &Prompt,
    status: u16,
    update: &mut impl FnMut(&str),
    cancelled: &impl Fn() -> bool,
) -> Reply {
    roundtrip(
        "deepseek",
        status,
        "synthetic-private-error".into(),
        prompt,
        update,
        cancelled,
    )
    .map_err(|_| Failure::Invalid)?
}

fn roundtrip(
    vendor: &'static str,
    status: u16,
    payload: String,
    prompt: &Prompt,
    update: &mut impl FnMut(&str),
    cancelled: &impl Fn() -> bool,
) -> Result<Reply, Box<dyn std::error::Error>> {
    let worker = prompt.input.get("operation").is_some();
    let replay = !prompt.history.is_empty();
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let base = format!("http://{addr}/v1");
    let mut provider = if vendor == "gateway" {
        let cfg = rig_core::providers::openai::OpenAIConfig::new("fixture")
            .with_route(rig_core::providers::openai::Route::Chat);
        Provider::from_config("vendor/flash", ProviderConfig::OpenAi(cfg))
    } else {
        Provider::new(&format!("{vendor}/model-test"), "fixture".into())
    }
    .ok_or("config")?;
    provider.config = provider.config.with_base_url(&base);
    provider.origin = base.parse()?;
    let server = std::thread::spawn(move || -> Option<()> {
        let (mut stream, _) = listener.accept().ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        let mut reader = BufReader::new(&stream);
        let mut lines = String::new();
        let mut len = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if line == "\r\n" {
                break;
            }
            let lower = line.to_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                len = value.trim().parse::<usize>().ok()?;
            }
            lines.push_str(&lower);
        }
        assert!(lines.starts_with("post /v1/"));
        assert!(lines.contains("fixture"));
        if matches!(vendor, "deepseek" | "gateway") {
            assert!(lines.starts_with("post /v1/chat/completions "));
            assert!(lines.contains("authorization: bearer fixture"));
        }
        let mut buf = vec![0; len];
        reader.read_exact(&mut buf).ok()?;
        let data: Value = serde_json::from_slice(&buf).ok()?;
        if vendor == "gateway" {
            assert_eq!(data["model"], "vendor/flash");
        }
        if matches!(vendor, "deepseek" | "gateway") {
            assert_eq!(data["stream"], true);
            if worker {
                let messages = data["messages"].as_array()?;
                assert_eq!(messages.len(), if replay { 4 } else { 2 });
                assert!(
                    data["tools"]
                        .as_array()?
                        .iter()
                        .any(|t| t["function"]["name"] == "read")
                );
                assert!(
                    data["tools"]
                        .as_array()?
                        .iter()
                        .all(|t| t["function"]["name"] != "write")
                );
                if replay {
                    assert_eq!(messages[2]["tool_calls"][0]["id"], "wire-7");
                    assert_eq!(messages[3]["tool_call_id"], "wire-7");
                    assert!(
                        messages[3]["content"]
                            .to_string()
                            .contains("local-evidence-71")
                    );
                    assert!(
                        !messages[1]["content"]
                            .to_string()
                            .contains("local-evidence-71")
                    );
                }
            } else {
                assert_eq!(data["messages"][2]["tool_calls"][0]["id"], "call0");
                assert_eq!(data["messages"][3]["tool_call_id"], "call0");
                assert_eq!(data["tools"][0]["function"]["name"], "read");
            }
        }
        write!(stream,"HTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}").ok()?;
        Some(())
    });
    let out = provider.run_policy(
        prompt,
        Duration::from_secs(5),
        cancelled,
        update,
        retry::Policy {
            retries: 0,
            base: Duration::ZERO,
        },
    );
    let _ = std::net::TcpStream::connect(addr);
    server
        .join()
        .map_err(|_| "server failed")?
        .ok_or("no request")?;
    Ok(out)
}

#[test]
fn streamed_text_distinguishes_drafts_from_final_answer() -> TestResult {
    let data = event(json!({"role":"assistant","content":"你"}), None)
        + &event(json!({"content":"好"}), None)
        + &event(json!({}), Some("stop"))
        + "data: [DONE]\n\n";
    let mut drafts = vec![];
    let raw =
        exercise(200, data, |s| drafts.push(s.to_owned()))?.map_err(|_| "no final response")?;
    assert_eq!(raw.text(), "你好");
    assert_eq!(drafts, ["你", "你好"]);
    Ok(())
}

#[test]
fn tool_fragments_only_reach_dispatch_after_finish() -> TestResult {
    let chunks = event(
        json!({"role":"assistant","tool_calls":[{"index":0,"type":"function","id":"next","function":{"name":"read","arguments":"{\"path\":"}}]}),
        None,
    ) + &event(
        json!({"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]}),
        None,
    );
    let data = chunks.clone() + &event(json!({}), Some("tool_calls")) + "data: [DONE]\n\n";
    let mut draft = false;
    let raw = exercise(200, data, |_| draft = true)?.map_err(|_| "missing call")?;
    assert!(!draft);
    let call = raw.tool_calls().next().ok_or("missing native call")?;
    assert_eq!(call.id.wire(), "next");
    assert_eq!(call.function.name.as_str(), "read");
    assert_eq!(call.function.arguments["path"], "a");
    assert!(exercise(200, chunks.clone(), |_| {})?.is_err());
    assert!(exercise(401, chunks, |_| {})?.is_err());
    Ok(())
}

#[test]
fn official_dialects_stream_offline() -> TestResult {
    let mut claude = String::new();
    for frame in [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"fixture","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ] {
        claude.push_str(&format!(
            "event: {}\ndata: {frame}\n\n",
            frame["type"].as_str().ok_or("event")?
        ));
    }
    let gemini = json!({"candidates":[{"content":{"parts":[{"text":"ok"}],"role":"model"},"finishReason":"STOP","index":0}]});
    let openai = json!({"type":"response.completed","response":{"id":"resp_1","model":"fixture","status":"completed","output":[{"type":"message","role":"assistant","id":"msg_1","status":"completed","content":[{"type":"output_text","text":"ok","annotations":[]}]}]}});
    let deepseek = event(json!({"role":"assistant","content":"ok"}), None)
        + &event(json!({}), Some("stop"))
        + "data: [DONE]\n\n";
    for (vendor, data) in [
        ("gateway", deepseek.clone()),
        ("deepseek", deepseek),
        (
            "openai",
            format!("event: response.completed\ndata: {openai}\n\n"),
        ),
        ("anthropic", claude),
        ("gemini", format!("data: {gemini}\n\n")),
    ] {
        let result = exchange(vendor, 200, data, &mut |_| {}, &|| false)
            .map_err(|e| format!("{vendor}: {e}"))?;
        assert_eq!(result.map_err(|_| vendor)?.text(), "ok", "{vendor}");
    }
    Ok(())
}

#[test]
fn cancellation_discards_already_streaming_text() -> TestResult {
    let cancelled = std::cell::Cell::new(false);
    let stream = event(json!({"role":"assistant","content":"partial"}), None)
        + &event(json!({}), Some("stop"))
        + "data: [DONE]\n\n";
    let out = exchange(
        "deepseek",
        200,
        stream,
        &mut |_| cancelled.set(true),
        &|| cancelled.get(),
    )?;
    assert!(cancelled.get() && matches!(out, Err(Failure::Cancelled)));
    Ok(())
}

#[test]
fn timeout_and_cancel_have_distinct_notices() -> TestResult {
    let p = Provider::new("deepseek/test", "synthetic".into()).ok_or("provider")?;
    let prompt = body(vec![])?;
    assert!(matches!(
        p.run(&prompt, Duration::ZERO, &|| false, &mut |_| {}),
        Err(Failure::Timeout)
    ));
    assert!(matches!(
        p.run(&prompt, Duration::from_secs(1), &|| true, &mut |_| {}),
        Err(Failure::Cancelled)
    ));
    assert_eq!(Failure::Config.notice(), "model_config");
    Ok(())
}

#[test]
fn failed_tls_handshake_has_one_bounded_retry_budget() -> TestResult {
    check_attempts("https", 4)
}

#[test]
fn lost_model_reply_retries_only_sampling() -> TestResult {
    check_attempts("http", 4)
}

fn check_attempts(scheme: &'static str, expected: usize) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let mut provider = Provider::new("deepseek/test", "fixture".into()).ok_or("config")?;
    let base = format!("{scheme}://{addr}/v1");
    provider.config = provider.config.with_base_url(&base);
    provider.origin = base.parse()?;
    let server = std::thread::spawn(move || -> std::io::Result<usize> {
        let mut attempts = 0;
        for connection in listener.incoming() {
            let mut socket = connection?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut hello = [0; 8192];
            if socket.read(&mut hello)? == 0 {
                break;
            }
            attempts += 1;
            if scheme == "https" {
                assert_eq!(hello[0], 22, "只接受 TLS 握手");
                // TLS fatal alert: handshake_failure。未交换 HTTP 数据。
                socket.write_all(&[21, 3, 3, 0, 2, 2, 40])?;
            } else {
                assert_eq!(hello[0], b'P', "收到 POST 后断开，不返回任何数据");
            }
        }
        Ok(attempts)
    });
    let reply = provider.run_policy(
        &body(vec![])?,
        Duration::from_secs(5),
        &|| false,
        &mut |_| {},
        retry::Policy {
            base: Duration::ZERO,
            ..retry::DEFAULT
        },
    );
    let _ = std::net::TcpStream::connect(addr);
    let attempts = server.join().map_err(|_| "server failed")??;
    assert!(matches!(reply, Err(Failure::Network)));
    assert_eq!(attempts, expected);
    Ok(())
}

// 每次重连都必须重用同一份模型输入。失败采样的草稿和半个工具调用不得进入下一次请求。
fn recover_stream(
    responses: Vec<String>,
    cancel_on_backoff: bool,
) -> Result<(Reply, usize, Vec<String>), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let mut provider = Provider::new("deepseek/test", "fixture".into()).ok_or("config")?;
    let base = format!("http://{addr}/v1");
    provider.config = provider.config.with_base_url(&base);
    provider.origin = base.parse()?;
    let server = std::thread::spawn(move || -> std::io::Result<usize> {
        let mut first = Vec::new();
        let mut n = 0;
        for response in responses {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut reader = BufReader::new(&socket);
            let mut size = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(n);
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(len) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = len.trim().parse().unwrap_or_default();
                }
            }
            assert!(size > 0);
            let mut bytes = vec![0; size];
            reader.read_exact(&mut bytes)?;
            if n == 0 {
                first = bytes;
            } else {
                assert!(bytes == first, "retry changed the request");
            }
            n += 1;
            socket.write_all(response.as_bytes())?;
        }
        Ok(n)
    });
    let mut drafts = Vec::new();
    let cancel = std::cell::Cell::new(false);
    let history = super::exchange(vec![Receipt {
        call: ToolCall::from_wire(
            "already-executed",
            ToolFunction::new(ToolName::new("write")?, json!({})),
        ),
        result: json!({"written":5}),
        error: false,
    }]);
    let reply = provider.run_policy(
        &body(history.to_vec())?,
        Duration::from_secs(5),
        &|| cancel.get(),
        &mut |v| {
            if cancel_on_backoff && v.contains("重新连接") {
                cancel.set(true);
            }
            drafts.push(v.to_owned())
        },
        retry::Policy {
            base: if cancel_on_backoff {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            },
            ..retry::DEFAULT
        },
    );
    let _ = std::net::TcpStream::connect(addr);
    Ok((
        reply,
        server.join().map_err(|_| "fake provider failed")??,
        drafts,
    ))
}
fn sse(payload: String) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{payload}"
    )
}
fn recovered() -> String {
    sse(
        event(json!({"role":"assistant","content":"recovered"}), None)
            + &event(json!({}), Some("stop"))
            + "data: [DONE]\n\n",
    )
}
#[test]
fn interrupted_sampling_keeps_history_and_discards_partial_calls() -> TestResult {
    let partial = sse(event(json!({"role":"assistant","content":"draft"}), None)
        + &event(
            json!({"tool_calls":[{"index":0,"type":"function","id":"partial","function":{"name":"write","arguments":"{"}}]}),
            None,
        ));
    let (result, n, updates) = recover_stream(
        vec![
            partial,
            "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".into(),
            "HTTP/1.1 429 Slow\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n".into(),
            recovered(),
        ],
        false,
    )?;
    assert_eq!(n, 4, "{result:?}");
    let answer = result.map_err(|_| "no answer")?;
    assert_eq!(answer.text(), "recovered");
    assert_eq!(answer.tool_calls().count(), 0);
    assert!(updates.iter().any(|s| s == "draft"));
    assert_eq!(updates.iter().filter(|s| s.is_empty()).count(), 3);
    Ok(())
}
#[test]
fn retry_respects_server_delay_credentials_and_stop() -> TestResult {
    for (status, expected) in [
        ("401 Unauthorized", Failure::Auth),
        ("429 Slow\r\nRetry-After: 120", Failure::RateLimit),
        ("403 Denied", Failure::Auth),
        ("400 Bad", Failure::Request),
    ] {
        let (result, n, _) = recover_stream(
            vec![
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n"),
                recovered(),
            ],
            false,
        )?;
        assert_eq!(n, 1, "{status}");
        assert_eq!(result.err(), Some(expected));
    }
    let (result, n, _) = recover_stream(
        vec![
            "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n".into(),
            recovered(),
        ],
        true,
    )?;
    assert_eq!(result.err(), Some(Failure::Cancelled));
    assert_eq!(n, 1);
    Ok(())
}
