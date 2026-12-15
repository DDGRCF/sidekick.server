//! 设备管理、配对、推送与设备码批准的处理函数。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::config::{RelayConfig, default_relay_config};
use sidekick_core::net::http::HttpRequest;
use sidekick_core::store::Store;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn server_with(
    config: RelayConfig,
) -> Result<(AuthServer, Arc<AtomicI64>), Box<dyn std::error::Error>> {
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let store = Store::open(
        std::path::Path::new(":memory:"),
        Arc::new({
            let clock = Arc::clone(&clock);
            move || clock.load(Ordering::SeqCst)
        }),
    )?;
    store.migrate()?;
    let server = AuthServer::new(config, store, SigningKey::from_bytes(&[9u8; 32]));
    Ok((server, clock))
}

fn base_config() -> RelayConfig {
    let mut config = default_relay_config();
    config.require_totp = false;
    config.public_url = "https://relay.example.com".to_owned();
    config
}

fn request(
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    token: Option<&str>,
) -> Result<HttpRequest, Box<dyn std::error::Error>> {
    let (clean_path, query) = match path.split_once('?') {
        Some((clean, query)) => (clean.to_owned(), query.to_owned()),
        None => (path.to_owned(), String::new()),
    };
    let mut request = HttpRequest {
        method: method.to_owned(),
        path: clean_path,
        query,
        ..Default::default()
    };
    if let Some(body) = body {
        request.body = serde_json::to_vec(&body)?;
    }
    if let Some(token) = token {
        request
            .headers
            .insert("authorization".to_owned(), format!("Bearer {token}"));
    }
    Ok(request)
}

fn body_json(
    response: &sidekick_core::net::http::HttpResponse,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    Ok(serde_json::from_slice(&response.body)?)
}

fn token_pair(
    server: &AuthServer,
    user_id: &str,
    device_id: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let response = server.issue_token_pair(user_id, device_id);
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let access = body["access_token"].as_str().ok_or("缺 access")?.to_owned();
    let refresh = body["refresh_token"]
        .as_str()
        .ok_or("缺 refresh")?
        .to_owned();
    Ok((access, refresh))
}

#[test]
fn create_and_list_devices() -> TResult {
    let (server, _clock) = server_with(base_config())?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let (access, _refresh) = token_pair(&server, &user.id, "")?;

    // 未带令牌。
    let response = server.handle(
        &request("POST", "/devices", Some(serde_json::json!({})), None)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);

    // 参数校验。
    for body in [
        serde_json::json!({}),
        serde_json::json!({"kind": "tablet", "name": "n", "pubkey": "p"}),
        serde_json::json!({"kind": "phone", "name": "", "pubkey": "p"}),
        serde_json::json!({"kind": "phone", "name": "n", "pubkey": ""}),
    ] {
        let response = server.handle(
            &request("POST", "/devices", Some(body), Some(&access))?,
            "127.0.0.1:1",
        );
        assert_eq!(response.status, 400);
    }

    // 成功登记手机。
    let response = server.handle(
        &request(
            "POST",
            "/devices",
            Some(serde_json::json!({"kind": "phone", "name": "Pixel", "pubkey": "pk-1"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let device_id = body["device_id"].as_str().ok_or("缺 device_id")?.to_owned();
    assert_eq!(body["device"]["kind"], "phone");
    assert_eq!(body["device"]["name"], "Pixel");
    assert_eq!(body["device"]["user_id"], "u1");
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    assert!(body["expires_at_ms"].is_i64());
    // 审计记录。
    let events = server.store.list_audit_events(10, 0)?;
    assert!(
        events
            .iter()
            .any(|event| event.event == "device_registered" && event.detail == "phone:Pixel")
    );

    // 再登记一台 bridge 并设在线标记。
    let response = server.handle(
        &request(
            "POST",
            "/devices/pair",
            Some(serde_json::json!({"kind": "bridge", "name": "Laptop", "pubkey": "pk-2"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let bridge_id = body_json(&response)?["device_id"]
        .as_str()
        .ok_or("缺 bridge id")?
        .to_owned();

    let online_id = device_id.clone();
    let mut server = server;
    server.is_device_online = Some(Arc::new(move |id: &str| id == online_id));
    let response = server.handle(
        &request("GET", "/devices", None, Some(&access))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let devices = body["devices"].as_array().ok_or("缺 devices")?;
    assert_eq!(devices.len(), 2);
    let phone = devices
        .iter()
        .find(|device| device["id"] == device_id.as_str())
        .ok_or("缺手机")?;
    assert_eq!(phone["online"], true);
    let bridge = devices
        .iter()
        .find(|device| device["id"] == bridge_id.as_str())
        .ok_or("缺 bridge")?;
    assert_eq!(bridge["online"], false);
    assert_eq!(bridge["enroll_state"], "approved");
    Ok(())
}

#[test]
fn enrollment_flow_bridge_and_phone() -> TResult {
    let (server, _clock) = server_with(base_config())?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let (access, _) = token_pair(&server, &user.id, "")?;
    // 登记 bridge 并取绑定 bridge 的令牌。
    let response = server.handle(
        &request(
            "POST",
            "/devices",
            Some(serde_json::json!({"kind": "bridge", "name": "Laptop", "pubkey": "pk-b"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    let created = body_json(&response)?;
    let bridge_id = created["device_id"].as_str().ok_or("缺 bridge")?.to_owned();
    let bridge_token = created["access_token"]
        .as_str()
        .ok_or("缺 bridge token")?
        .to_owned();
    // 登记 phone 并取绑定 phone 的令牌。
    let response = server.handle(
        &request(
            "POST",
            "/devices",
            Some(serde_json::json!({"kind": "phone", "name": "Pixel", "pubkey": "pk-p"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    let created = body_json(&response)?;
    let phone_id = created["device_id"].as_str().ok_or("缺 phone")?.to_owned();
    let phone_token = created["access_token"]
        .as_str()
        .ok_or("缺 phone token")?
        .to_owned();

    // 无设备令牌不能创建配对。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll",
            Some(serde_json::json!({})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "device_required");

    // 手机令牌（非 bridge）不能创建配对。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll",
            Some(serde_json::json!({})),
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "bridge_device_required");

    // bridge 创建配对。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll",
            Some(serde_json::json!({})),
            Some(&bridge_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let enroll_id = body["enroll_id"].as_str().ok_or("缺 enroll_id")?.to_owned();
    let user_code = body["user_code"].as_str().ok_or("缺 user_code")?.to_owned();
    let poll_token = body["poll_token"]
        .as_str()
        .ok_or("缺 poll_token")?
        .to_owned();
    assert_eq!(user_code.len(), 6);
    assert!(user_code.chars().all(|ch| ch.is_ascii_digit()));

    // 轮询：缺 token → 400；未知 → 404；他人设备 → 403；正常 → pending。
    let response = server.handle(
        &request("GET", "/devices/enroll/poll", None, Some(&bridge_token))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let response = server.handle(
        &request(
            "GET",
            "/devices/enroll/poll?token=nope",
            None,
            Some(&bridge_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);
    let response = server.handle(
        &request(
            "GET",
            &format!("/devices/enroll/poll?token={poll_token}"),
            None,
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let response = server.handle(
        &request(
            "GET",
            &format!("/devices/enroll/poll?token={poll_token}"),
            None,
            Some(&bridge_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["status"], "pending");

    // 手机批准：缺参数、未知 id、成功。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll/approve",
            Some(serde_json::json!({})),
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll/approve",
            Some(serde_json::json!({"enroll_id": "ghost"})),
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);
    // 用 user_code（别名 eid 字段）批准。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll/approve",
            Some(serde_json::json!({"user_code": user_code})),
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["enroll_id"], enroll_id);
    assert_eq!(body["bridge_device_id"], bridge_id);
    assert_eq!(body["bridge_name"], "Laptop");
    assert_eq!(body["bridge_pubkey"], "pk-b");
    // 重复批准 → 409。
    let response = server.handle(
        &request(
            "POST",
            "/devices/enroll/approve",
            Some(serde_json::json!({"enroll_id": enroll_id})),
            Some(&phone_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 409);

    // 轮询 → approved 并带手机信息。
    let response = server.handle(
        &request(
            "GET",
            &format!("/devices/enroll/poll?token={poll_token}"),
            None,
            Some(&bridge_token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["status"], "approved");
    assert_eq!(body["user_id"], "u1");
    assert_eq!(body["phone_device_id"], phone_id);
    assert_eq!(body["phone_pubkey"], "pk-p");
    Ok(())
}

#[test]
fn revoke_and_push_management() -> TResult {
    let mut config = base_config();
    config.require_totp = false;
    let (mut server, _clock) = server_with(config)?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let (access, _) = token_pair(&server, &user.id, "")?;
    let response = server.handle(
        &request(
            "POST",
            "/devices",
            Some(serde_json::json!({"kind": "phone", "name": "Pixel", "pubkey": "pk"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    let device_id = body_json(&response)?["device_id"]
        .as_str()
        .ok_or("缺 device_id")?
        .to_owned();

    // 吊销回调被触发。
    let revoked = Arc::new(AtomicBool::new(false));
    let revoked_flag = Arc::clone(&revoked);
    server.on_device_revoked = Some(Arc::new(move |_: &str| {
        revoked_flag.store(true, Ordering::SeqCst);
    }));
    let response = server.handle(
        &request(
            "DELETE",
            &format!("/devices/{device_id}"),
            None,
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    assert!(revoked.load(Ordering::SeqCst));
    // 再次吊销同一条记录：SQLite 的 UPDATE 计数包含命中行，与基线一样仍返回 200。
    let response = server.handle(
        &request(
            "DELETE",
            &format!("/devices/{device_id}"),
            None,
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    // 不存在的设备 → 404。
    let response = server.handle(
        &request("DELETE", "/devices/ghost", None, Some(&access))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);

    // 再建一台用于推送配置。
    let response = server.handle(
        &request(
            "POST",
            "/devices",
            Some(serde_json::json!({"kind": "phone", "name": "Phone2", "pubkey": "pk2"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    let device_id = body_json(&response)?["device_id"]
        .as_str()
        .ok_or("缺 device_id")?
        .to_owned();
    let push_path = format!("/devices/{device_id}/push");

    // 内网 endpoint 默认被拒。
    let response = server.handle(
        &request(
            "PUT",
            &push_path,
            Some(serde_json::json!({"endpoint": "http://127.0.0.1:9000/t", "kind": "ntfy"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "invalid_push_endpoint");
    // 非法 kind。
    let response = server.handle(
        &request(
            "PUT",
            &push_path,
            Some(serde_json::json!({"endpoint": "https://push.example.com/t", "kind": "apns"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "invalid_push_kind");
    // 未配置时测试推送 → 400。
    let test_path = format!("/devices/{device_id}/push/test");
    let response = server.handle(
        &request(
            "POST",
            &test_path,
            Some(serde_json::json!({})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "push_not_configured");

    // 成功配置（放行内网用于测试）。
    server.push_allow_private = true;
    let response = server.handle(
        &request(
            "PUT",
            &push_path,
            Some(serde_json::json!({"endpoint": "http://127.0.0.1:9000/topic", "kind": "ntfy"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["push_endpoint"], "http://127.0.0.1:9000/topic");
    assert_eq!(body["push_kind"], "ntfy");

    // 注入推送传输：成功 200。
    let received = Arc::new(AtomicBool::new(false));
    let received_flag = Arc::clone(&received);
    server.push_transport = Some(Arc::new(
        move |request: &sidekick_core::runtime::http::HttpRequest| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.url, "http://127.0.0.1:9000/topic");
            assert!(request.headers.iter().any(|(name, _)| name == "Title"));
            let body: serde_json::Value =
                serde_json::from_slice(request.body.as_deref().unwrap_or(&[])).unwrap_or_default();
            assert_eq!(body["kind"], "test");
            received_flag.store(true, Ordering::SeqCst);
            Ok(sidekick_core::runtime::http::HttpResponse {
                status: 200,
                body: Vec::new(),
            })
        },
    ));
    let response = server.handle(
        &request(
            "POST",
            &test_path,
            Some(serde_json::json!({})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    assert!(received.load(Ordering::SeqCst));

    // 传输失败 → 502。
    server.push_transport = Some(Arc::new(|_: &sidekick_core::runtime::http::HttpRequest| {
        Err("connection refused".to_owned())
    }));
    let response = server.handle(
        &request(
            "POST",
            &test_path,
            Some(serde_json::json!({})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 502);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "push_delivery_failed");

    // 清除端点。
    let response = server.handle(
        &request("DELETE", &push_path, None, Some(&access))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let device = server.store.get_device(&device_id)?;
    assert!(device.push_endpoint.is_empty());
    // 未知设备清除 → 404。
    let response = server.handle(
        &request("DELETE", "/devices/ghost/push", None, Some(&access))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);
    Ok(())
}

#[test]
fn device_code_approve_and_token() -> TResult {
    let (server, _clock) = server_with(base_config())?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let (access, _) = token_pair(&server, &user.id, "")?;

    // 批准页：内嵌 HTML + no-store。
    let response = server.handle(
        &request("GET", "/auth/device/approve", None, None)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let html = String::from_utf8_lossy(&response.body);
    assert!(html.contains("<!doctype html>"));
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "Cache-Control" && value == "no-store")
    );
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "Content-Type" && value.contains("text/html"))
    );

    // 两次生成设备码：一个批准，一个保持待批准。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/code",
            Some(serde_json::json!({})),
            None,
        )?,
        "127.0.0.1:1",
    );
    let first = body_json(&response)?;
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/code",
            Some(serde_json::json!({})),
            None,
        )?,
        "127.0.0.1:1",
    );
    let second = body_json(&response)?;
    let first_code = first["device_code"].as_str().ok_or("缺 code")?.to_owned();
    let first_user = first["user_code"]
        .as_str()
        .ok_or("缺 user_code")?
        .to_owned();
    let second_code = second["device_code"].as_str().ok_or("缺 code")?.to_owned();

    // 未批准 → 202 pending。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/token",
            Some(serde_json::json!({"device_code": first_code})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 202);
    assert_eq!(body_json(&response)?["status"], "pending");
    // 缺 device_code → 400；未知 → 404。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/token",
            Some(serde_json::json!({})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/token",
            Some(serde_json::json!({"device_code": "ghost"})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);

    // 批准需要鉴权；批准时大小写与空白被归一化。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/approve",
            Some(serde_json::json!({"user_code": first_user})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/approve",
            Some(serde_json::json!({"user_code": format!(" {} ", first_user.to_lowercase())})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    assert_eq!(body_json(&response)?["ok"], true);
    // 重复批准 → 409；未知 → 404；缺参 → 400。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/approve",
            Some(serde_json::json!({"user_code": first_user})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 409);
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/approve",
            Some(serde_json::json!({"user_code": "ZZZZZZ"})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/approve",
            Some(serde_json::json!({})),
            Some(&access),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);

    // 批准后换令牌：返回令牌对。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/token",
            Some(serde_json::json!({"device_code": first_code})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["user_id"], "u1");
    assert_eq!(body["device_id"], "");
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    // 另一条仍待批准。
    let response = server.handle(
        &request(
            "POST",
            "/auth/device/token",
            Some(serde_json::json!({"device_code": second_code})),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 202);
    let _ = BTreeMap::<String, String>::new();
    Ok(())
}
