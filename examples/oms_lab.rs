//! 隔离 Docker 实验环境的一次性设备登记器。只连接同一网络命名空间的回环 Relay。
#![forbid(unsafe_code)]

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sidekick_core::{
    bridge::creds,
    net::http::{self, HttpResponse},
    noise::peers::PeerStore,
};
use std::{
    error::Error,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
const TIMEOUT: Duration = Duration::from_secs(5);

fn post(path: &str, token: &str, body: Value) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&"127.0.0.1:18093".parse()?, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let body = body.to_string();
    let auth = if token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {token}\r\n")
    };
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:18093\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.take(65536).read_to_string(&mut response)?;
    if !response.starts_with("HTTP/1.1 200 ") {
        return Err(format!("Relay rejected {path}").into());
    }
    Ok(serde_json::from_str(
        response
            .split_once("\r\n\r\n")
            .ok_or("missing HTTP body")?
            .1,
    )?)
}

fn device_name(kind: &str) -> String {
    if kind == "bridge" && std::env::var("OMS_LAB_FREE").as_deref() == Ok("1") {
        return "OMS Rust · Pi Free".to_owned();
    }
    format!("OMS Rust · {kind}")
}

fn register(kind: &str, key: &str) -> Result<Value> {
    let login = post("/auth/dev/login", "", json!({}))?;
    let token = login["access_token"].as_str().ok_or("missing token")?;
    let mut result = post(
        "/devices/pair",
        token,
        json!({"kind":kind,"name":device_name(kind),"pubkey":key}),
    )?;
    result["user_id"] = login["user_id"].clone();
    Ok(result)
}

fn init(dir: &Path) -> Result<creds::DeviceRecord> {
    if dir.join("device.json").exists() {
        return Ok(creds::load_device(dir)?);
    }
    let identity = creds::load_or_create_identity(&dir.join("identity.key"))?;
    let pubkey = identity.pubkey_base64();
    let reply = register("bridge", &pubkey)?;
    let device = creds::DeviceRecord {
        device_id: reply["device_id"]
            .as_str()
            .ok_or("missing device")?
            .to_string(),
        device_name: device_name("bridge"),
        relay_url: "ws://127.0.0.1:18093".into(),
        pubkey,
    };
    creds::save_credentials(dir, &serde_json::from_value(reply)?)?;
    fs::write(dir.join("peers.json"), b"{}")?;
    creds::save_device(dir, &device)?;
    Ok(device)
}

fn main() -> Result<()> {
    let dir = Path::new("/lab/identity");
    let device = init(dir)?;
    let mut code = [0_u8; 8];
    getrandom::fill(&mut code).map_err(|_| "random source unavailable")?;
    let code = format!("{:016x}", u64::from_le_bytes(code));
    let listener = TcpListener::bind("127.0.0.1:18094")?;
    let key_file = Path::new("/run/oms/code");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    writeln!(options.open(key_file)?, "{code}")?;
    let started = Instant::now();
    for incoming in listener.incoming().take(64) {
        let mut stream = incoming?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let Ok(req) = http::read_request(&mut stream) else {
            continue;
        };
        if started.elapsed() >= Duration::from_secs(86400) {
            break;
        }
        let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
        let key = body["pubkey"].as_str().unwrap_or_default();
        let raw = STANDARD.decode(key).unwrap_or_default();
        if req.method != "POST"
            || req.path != "/lab/login"
            || body["code"].as_str() != Some(&code)
            || raw.len() != 32
            || raw.iter().all(|b| *b == 0)
        {
            let _ = http::write_response(&mut stream, &HttpResponse::text(403, "denied"));
            continue;
        }
        let phone = register("phone", key)?;
        let id = phone["device_id"].as_str().ok_or("missing phone id")?;
        PeerStore::load(Some(&dir.join("peers.json")))?.pin(id, &raw)?;
        let reply = HttpResponse::json(
            200,
            &json!({"bridge_id":device.device_id,"bridge_pubkey":device.pubkey,"tokens":phone}),
        )?;
        fs::remove_file(key_file)?;
        http::write_response(&mut stream, &reply)?;
        return Ok(());
    }
    fs::remove_file(key_file)?;
    Ok(())
}
