//! Bridge 凭据：身份密钥、指纹、0600 落盘、relay URL 变换与认证客户端。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use sidekick_core::bridge::creds::{
    AuthClient, AuthError, Credentials, DeviceRecord, Sleeper, fingerprint_from_base64,
    load_credentials, load_device, load_or_create_identity, relay_http_url, relay_ws_url,
    save_credentials, save_device,
};
use sidekick_core::runtime::http::{HttpRequest, HttpResponse, HttpTransport};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-creds-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn identity_is_persisted_and_stable() -> TResult {
    let dir = temp_dir("identity")?;
    let path = dir.join("identity.key");
    let first = load_or_create_identity(&path)?;
    assert_eq!(first.private_bytes().len(), 32);
    // 再次读取：同一密钥。
    let second = load_or_create_identity(&path)?;
    assert_eq!(first.private_bytes(), second.private_bytes());
    assert_eq!(first.public_bytes(), second.public_bytes());

    // 公钥 base64 与指纹自洽。
    let b64 = first.pubkey_base64();
    assert_eq!(fingerprint_from_base64(&b64), first.fingerprint());
    assert_eq!(first.fingerprint().len(), 12);
    assert!(fingerprint_from_base64("!!!").is_empty());

    // 权限 0600，且 canonically 是 base64 单行。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let raw = std::fs::read_to_string(&path)?;
    assert_eq!(raw.trim().len(), 44, "32 字节 base64 应为 44 字符");

    // 坏文件报错。
    std::fs::write(&path, "not-base64")?;
    assert!(load_or_create_identity(&path).is_err());
    std::fs::write(&path, "c2hvcnQ=")?;
    assert!(load_or_create_identity(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn device_and_credentials_roundtrip() -> TResult {
    let dir = temp_dir("files")?;
    let device = DeviceRecord {
        device_id: "dev-1".to_owned(),
        relay_url: "wss://relay.test".to_owned(),
        device_name: "laptop".to_owned(),
        pubkey: "abc".to_owned(),
    };
    save_device(&dir, &device)?;
    assert_eq!(load_device(&dir)?, device);
    let credentials = Credentials {
        access_token: "a".to_owned(),
        refresh_token: "r".to_owned(),
        expires_at_ms: 42,
        user_id: "u".to_owned(),
    };
    save_credentials(&dir, &credentials)?;
    assert_eq!(load_credentials(&dir)?, credentials);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["device.json", "credentials.json"] {
            let mode = std::fs::metadata(dir.join(name))?.permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
    }
    // 缺失文件报错。
    assert!(load_device(&dir.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn relay_urls_convert() {
    assert_eq!(relay_http_url("wss://relay.test/"), "https://relay.test");
    assert_eq!(
        relay_http_url("ws://localhost:8080/"),
        "http://localhost:8080"
    );
    assert_eq!(relay_http_url("https://relay.test"), "https://relay.test");
    assert_eq!(relay_ws_url("https://relay.test/"), "wss://relay.test");
    assert_eq!(relay_ws_url("http://localhost:8080"), "ws://localhost:8080");
    assert_eq!(relay_ws_url("wss://relay.test"), "wss://relay.test");
}

/// 记录请求并按队列回放的传输层。
struct StubTransport {
    responses: Mutex<Vec<(u16, Vec<u8>)>>,
    seen: Mutex<Vec<HttpRequest>>,
}

impl StubTransport {
    fn new(responses: Vec<(u16, Vec<u8>)>) -> Self {
        Self {
            responses: Mutex::new(responses),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl HttpTransport for StubTransport {
    fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        let mut seen = match self.seen.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        seen.push(request.clone());
        let mut responses = match self.responses.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if responses.is_empty() {
            return Err("no response queued".to_owned());
        }
        let (status, body) = responses.remove(0);
        Ok(HttpResponse { status, body })
    }
}

#[derive(Default)]
struct CountingSleeper {
    calls: Mutex<usize>,
}

impl Sleeper for CountingSleeper {
    fn sleep(&self, _duration: Duration) -> bool {
        let mut calls = match self.calls.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *calls += 1;
        true
    }
}

#[test]
fn device_login_polls_until_token_then_registers() -> TResult {
    let dir = temp_dir("login")?;
    let transport = StubTransport::new(vec![
        (200, br#"{"device_code":"dc","user_code":"UC","expires_in":600,"interval":0}"#.to_vec()),
        // 第一次轮询：待批准。
        (202, b"{}".to_vec()),
        // 第二次：发放令牌。
        (
            200,
            br#"{"access_token":"at","refresh_token":"rt","expires_at_ms":99}"#.to_vec(),
        ),
        // 注册设备。
        (
            200,
            br#"{"device_id":"dev-9","access_token":"at2","refresh_token":"rt2","expires_at_ms":123}"#
                .to_vec(),
        ),
    ]);
    let sleeper = CountingSleeper::default();
    let client = AuthClient::new(&transport, &sleeper, "wss://relay.test/", &dir);

    let code = client.start_device_login()?;
    assert_eq!(code.user_code, "UC");
    let (device, credentials) = client.poll_and_register_device(&code, "my-bridge", "")?;
    assert_eq!(device.device_id, "dev-9");
    assert_eq!(device.device_name, "my-bridge");
    assert_eq!(device.relay_url, "wss://relay.test");
    assert!(device.pubkey.len() > 40);
    assert_eq!(credentials.access_token, "at2");
    assert_eq!(credentials.refresh_token, "rt2");
    assert_eq!(credentials.expires_at_ms, 123);

    // 落盘且 0600。
    assert_eq!(load_device(&dir)?, device);
    assert_eq!(load_credentials(&dir)?, credentials);
    // 轮询期间等待过一次（202 → 再试）。
    let calls = match sleeper.calls.lock() {
        Ok(guard) => *guard,
        Err(poisoned) => *poisoned.into_inner(),
    };
    assert_eq!(calls, 1, "202 之后应等一个间隔");

    // 请求形状：注册带 Bearer 与 bridge kind。
    let seen = match transport.seen.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let register = seen
        .iter()
        .find(|request| request.url.ends_with("/devices"))
        .ok_or("应有注册请求")?;
    assert!(
        register
            .headers
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer at")
    );
    let body: serde_json::Value =
        serde_json::from_slice(register.body.as_deref().ok_or("应有 body")?)?;
    assert_eq!(body["kind"], "bridge");
    assert_eq!(body["name"], "my-bridge");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn refresh_marks_unauthorized_as_fatal_and_persists_success() -> TResult {
    let dir = temp_dir("refresh")?;
    // 401 → 致命。
    let transport = StubTransport::new(vec![(401, b"replayed".to_vec())]);
    let sleeper = CountingSleeper::default();
    let client = AuthClient::new(&transport, &sleeper, "https://relay.test", &dir);
    let error = client
        .refresh(&Credentials {
            refresh_token: "rt".to_owned(),
            ..Default::default()
        })
        .err()
        .ok_or("应失败")?;
    assert!(matches!(error, AuthError::Fatal(_)));
    assert!(error.to_string().contains("fatal auth error"));

    // 200 → 写回新的凭据。
    let transport = StubTransport::new(vec![(
        200,
        br#"{"access_token":"new","refresh_token":"newr","expires_at_ms":5}"#.to_vec(),
    )]);
    let client = AuthClient::new(&transport, &sleeper, "https://relay.test", &dir);
    let next = client.refresh(&Credentials {
        refresh_token: "rt".to_owned(),
        ..Default::default()
    })?;
    assert_eq!(next.access_token, "new");
    assert_eq!(load_credentials(&dir)?.refresh_token, "newr");

    // 500 → 普通错误（可重试）。
    let transport = StubTransport::new(vec![(500, b"boom".to_vec())]);
    let client = AuthClient::new(&transport, &sleeper, "https://relay.test", &dir);
    let error = client
        .refresh(&Credentials::default())
        .err()
        .ok_or("应失败")?;
    assert!(!error.is_fatal());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn enrollment_and_logout_flows() -> TResult {
    let dir = temp_dir("enroll")?;
    let transport = StubTransport::new(vec![
        (
            200,
            br#"{"enroll_id":"e1","user_code":"UU","poll_token":"pt"}"#.to_vec(),
        ),
        (
            200,
            br#"{"status":"approved","user_id":"u1","phone_device_id":"p1","phone_pubkey":"pk"}"#
                .to_vec(),
        ),
    ]);
    let sleeper = CountingSleeper::default();
    let client = AuthClient::new(&transport, &sleeper, "https://relay.test", &dir);
    let credentials = Credentials {
        access_token: "at".to_owned(),
        ..Default::default()
    };
    let (enroll, same_credentials) = client.create_enrollment(&credentials)?;
    assert_eq!(enroll.poll_token, "pt");
    assert_eq!(same_credentials.access_token, "at");
    let poll = client.poll_enrollment(&credentials, "pt")?;
    assert_eq!(poll.status, "approved");
    assert_eq!(poll.phone_pubkey, "pk");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn logout_removes_local_state() -> TResult {
    let dir = temp_dir("logout")?;
    save_device(
        &dir,
        &DeviceRecord {
            device_id: "dev-1".to_owned(),
            ..Default::default()
        },
    )?;
    save_credentials(
        &dir,
        &Credentials {
            access_token: "at".to_owned(),
            refresh_token: "rt".to_owned(),
            ..Default::default()
        },
    )?;
    let transport = StubTransport::new(vec![(200, b"{}".to_vec()), (200, b"{}".to_vec())]);
    let sleeper = CountingSleeper::default();
    let client = AuthClient::new(&transport, &sleeper, "https://relay.test", &dir);
    client.logout()?;
    assert!(!dir.join("device.json").exists());
    assert!(!dir.join("credentials.json").exists());
    let seen = match transport.seen.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, "DELETE");
    assert!(seen[0].url.ends_with("/devices/dev-1"));
    assert_eq!(seen[1].url, "https://relay.test/auth/logout");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// 占位：确认 `Path` 导入被使用。
#[allow(dead_code)]
fn as_path(path: &Path) -> &Path {
    path
}
