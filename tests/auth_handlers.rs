//! 认证 HTTP 处理：路由分发、设备码、令牌交换/刷新/登出与 MFA 分支。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::auth::tokens::{hash_token, verify_access_token};
use sidekick_core::config::{RelayConfig, default_relay_config};
use sidekick_core::net::http::HttpRequest;
use sidekick_core::store::Store;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn test_key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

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
    let server = AuthServer::new(config, store, test_key());
    Ok((server, clock))
}

fn post(path: &str, body: serde_json::Value) -> Result<HttpRequest, Box<dyn std::error::Error>> {
    let body = serde_json::to_vec(&body)?;
    let mut request = HttpRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        ..Default::default()
    };
    request.body = body;
    Ok(request)
}

fn get(path: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        ..Default::default()
    }
}

#[test]
fn relay_info_and_request_id() -> TResult {
    let mut config = default_relay_config();
    config.public_url = "https://relay.example.com/".to_owned();
    config.require_totp = true;
    config.dev_login = true;
    let (server, _clock) = server_with(config)?;

    let mut request = get("/auth/relay");
    request
        .headers
        .insert("x-request-id".to_owned(), "rid-123".to_owned());
    let response = server.handle(&request, "127.0.0.1:5555");
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["public_url"], "https://relay.example.com");
    assert_eq!(body["require_totp"], true);
    assert_eq!(body["dev_login"], true);
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "X-Request-Id" && value == "rid-123")
    );

    // 非回环对端 → dev_login 不可用；未匹配路由 → 404。
    let response = server.handle(&get("/auth/relay"), "10.0.0.5:5555");
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["dev_login"], false);
    let response = server.handle(&get("/nope"), "127.0.0.1:1");
    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "not_found");
    // 需要鉴权的路由缺令牌 → 401。
    let response = server.handle(&get("/devices"), "127.0.0.1:1");
    assert_eq!(response.status, 401);
    // 未迁移的处理函数（管理员用户列表）带上有效令牌后返回 501。
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let issued = server.issue_token_pair(&user.id, "");
    let body: serde_json::Value = serde_json::from_slice(&issued.body)?;
    let access = body["access_token"].as_str().ok_or("缺 access")?;
    let mut request = get("/admin/users");
    request
        .headers
        .insert("authorization".to_owned(), format!("Bearer {access}"));
    let response = server.handle(&request, "127.0.0.1:1");
    assert_eq!(response.status, 501);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "not_implemented");
    Ok(())
}

#[test]
fn device_code_flow_persists() -> TResult {
    let mut config = default_relay_config();
    config.public_url = "https://relay.example.com/".to_owned();
    let (server, _clock) = server_with(config)?;
    let response = server.handle(
        &post("/auth/device/code", serde_json::json!({}))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let device_code = body["device_code"].as_str().ok_or("缺 device_code")?;
    let user_code = body["user_code"].as_str().ok_or("缺 user_code")?;
    assert!(!device_code.is_empty());
    assert_eq!(user_code.len(), 8);
    assert!(
        user_code
            .chars()
            .all(|ch| "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(ch))
    );
    assert_eq!(
        body["verification_uri"],
        "https://relay.example.com/auth/device/approve"
    );
    assert_eq!(body["expires_in"], 600);
    assert_eq!(body["interval"], 5);
    // 落库可查。
    let stored = server.store.get_device_code(device_code)?;
    assert_eq!(stored.user_code, user_code);
    assert_eq!(stored.interval_s, 5);
    assert!(stored.user_id.is_empty());
    // 两次请求生成不同码。
    let second = server.handle(
        &post("/auth/device/code", serde_json::json!({}))?,
        "127.0.0.1:1",
    );
    let second_body: serde_json::Value = serde_json::from_slice(&second.body)?;
    assert_ne!(second_body["device_code"], body["device_code"]);
    Ok(())
}

#[test]
fn token_exchange_and_refresh_cycle() -> TResult {
    let mut config = default_relay_config();
    config.require_totp = false;
    config.public_url = "https://relay.example.com".to_owned();
    let (server, clock) = server_with(config)?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "https://a/x.png")?;

    // 缺 code。
    let response = server.handle(
        &post("/auth/token/exchange", serde_json::json!({}))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    // 未知 code。
    let response = server.handle(
        &post("/auth/token/exchange", serde_json::json!({"code": "nope"}))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);

    // 有效授权码 → 令牌对。
    let now = clock.load(Ordering::SeqCst);
    server
        .store
        .create_auth_code("code-1", &user.id, now + 60_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-1"}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["user_id"], "u1");
    assert_eq!(body["device_id"], "");
    let access = body["access_token"].as_str().ok_or("缺 access_token")?;
    let refresh = body["refresh_token"].as_str().ok_or("缺 refresh_token")?;
    let exp = body["expires_at_ms"].as_i64().ok_or("缺 exp")?;
    assert_eq!(exp, (now / 1000 + 900) * 1000);
    // access 可校验。
    let claims = verify_access_token(&server.signing.verifying_key(), access, now / 1000)?;
    assert_eq!(claims.subject, "u1");
    // 同一授权码不可重放。
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-1"}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);

    // 刷新：换发新对。
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let refreshed: serde_json::Value = serde_json::from_slice(&response.body)?;
    let new_refresh = refreshed["refresh_token"].as_str().ok_or("缺新 refresh")?;
    assert_ne!(new_refresh, refresh);
    assert_eq!(refreshed["user_id"], "u1");

    // 旧刷新令牌重放 → 401 + 审计事件。
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_refresh_token");
    let events = server.store.list_audit_events(10, 0)?;
    assert!(
        events.iter().any(|event| event.event == "refresh_replay"),
        "应记录 refresh_replay 审计"
    );
    // 重放后整个令牌族被吊销：新令牌也失效。
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": new_refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);

    // 缺 refresh_token。
    let response = server.handle(
        &post("/auth/token/refresh", serde_json::json!({}))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);

    // 登出：吊销令牌族后刷新失败；空请求体也返回 ok。
    server
        .store
        .create_auth_code("code-2", &user.id, now + 60_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-2"}),
        )?,
        "127.0.0.1:1",
    );
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let refresh = body["refresh_token"]
        .as_str()
        .ok_or("缺 refresh")?
        .to_owned();
    let response = server.handle(
        &post(
            "/auth/logout",
            serde_json::json!({"refresh_token": refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(hash_token(&refresh).len(), 64);
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let response = server.handle(&post("/auth/logout", serde_json::json!({}))?, "127.0.0.1:1");
    assert_eq!(response.status, 200);
    Ok(())
}

#[test]
fn require_totp_returns_mfa_ticket() -> TResult {
    let mut config = default_relay_config();
    config.require_totp = true;
    let (server, clock) = server_with(config)?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let now = clock.load(Ordering::SeqCst);
    server
        .store
        .create_auth_code("code-mfa", &user.id, now + 60_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-mfa"}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 202);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["mfa_required"], true);
    assert_eq!(body["totp_enrolled"], false);
    let ticket = body["mfa_ticket"].as_str().ok_or("缺 mfa_ticket")?;
    assert_eq!(server.store.get_mfa_ticket(ticket)?, "u1");
    // 禁用账号被拒绝。
    server.store.set_user_disabled("u1", true)?;
    server
        .store
        .create_auth_code("code-disabled", &user.id, now + 60_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-disabled"}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "account_disabled");
    Ok(())
}

#[test]
fn authenticate_and_refresh_respect_device_revocation() -> TResult {
    let mut config = default_relay_config();
    config.require_totp = false;
    config.public_url = "https://relay.example.com".to_owned();
    let (server, clock) = server_with(config)?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    // 绑定设备的令牌对。
    let response = server.issue_token_pair(&user.id, "dev-1");
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let access = body["access_token"].as_str().ok_or("缺 access")?.to_owned();
    let refresh = body["refresh_token"]
        .as_str()
        .ok_or("缺 refresh")?
        .to_owned();

    // Bearer 校验。
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("authorization".to_owned(), format!("Bearer {access}"));
    let auth = server.authenticate(&headers).ok_or("应通过鉴权")?;
    assert_eq!(auth.0, "u1");
    assert_eq!(auth.1, "dev-1");
    // 缺头与坏令牌。
    assert!(
        server
            .authenticate(&std::collections::BTreeMap::new())
            .is_none()
    );
    let mut headers = std::collections::BTreeMap::new();
    headers.insert("authorization".to_owned(), "Bearer bad".to_owned());
    assert!(server.authenticate(&headers).is_none());

    // 设备被吊销后刷新失败。
    let now = clock.load(Ordering::SeqCst);
    server.store.create_device(sidekick_core::store::Device {
        id: "dev-1".to_owned(),
        user_id: "u1".to_owned(),
        kind: "phone".to_owned(),
        name: "Phone".to_owned(),
        pubkey: "pk".to_owned(),
        enroll_state: "approved".to_owned(),
        push_endpoint: String::new(),
        push_kind: String::new(),
        created_at: now,
        last_seen_at: now,
        revoked_at: None,
    })?;
    // 设备存在时刷新成功。
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": refresh}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let refresh2 = body["refresh_token"]
        .as_str()
        .ok_or("缺 refresh")?
        .to_owned();
    assert_eq!(body["device_id"], "dev-1");
    // 吊销设备后刷新被拒。
    server.store.revoke_device("u1", "dev-1")?;
    let response = server.handle(
        &post(
            "/auth/token/refresh",
            serde_json::json!({"refresh_token": refresh2}),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "device_revoked");
    Ok(())
}
