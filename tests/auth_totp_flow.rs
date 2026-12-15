//! TOTP 注册、确认与验证（含恢复码与 MFA 工单）。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::auth::server::totp_code;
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
    let server = AuthServer::new(config, store, SigningKey::from_bytes(&[3u8; 32]));
    Ok((server, clock))
}

fn base_config(require_totp: bool) -> RelayConfig {
    let mut config = default_relay_config();
    config.require_totp = require_totp;
    config.public_url = "https://relay.example.com".to_owned();
    config
}

fn post(
    path: &str,
    body: serde_json::Value,
    token: Option<&str>,
) -> Result<HttpRequest, Box<dyn std::error::Error>> {
    let mut request = HttpRequest {
        method: "POST".to_owned(),
        path: path.to_owned(),
        body: serde_json::to_vec(&body)?,
        ..Default::default()
    };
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

fn access_token(server: &AuthServer, user_id: &str) -> Result<String, Box<dyn std::error::Error>> {
    let response = server.issue_token_pair(user_id, "");
    let body = body_json(&response)?;
    Ok(body["access_token"].as_str().ok_or("缺 access")?.to_owned())
}

#[test]
fn enroll_and_confirm_with_bearer() -> TResult {
    let (server, clock) = server_with(base_config(false))?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let token = access_token(&server, &user.id)?;

    // 无凭证 → 401。
    let response = server.handle(
        &post("/auth/totp/enroll", serde_json::json!({}), None)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);

    // 注册：返回密钥与 otpauth URI。
    let response = server.handle(
        &post("/auth/totp/enroll", serde_json::json!({}), Some(&token))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let secret = body["secret"].as_str().ok_or("缺 secret")?.to_owned();
    assert_eq!(secret.len(), 32);
    assert!(
        secret
            .chars()
            .all(|ch| "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".contains(ch))
    );
    let uri = body["otpauth_uri"].as_str().ok_or("缺 uri")?;
    assert!(uri.starts_with("otpauth://totp/sidekick-relay:octocat?"));
    assert!(uri.contains("algorithm=SHA1"));
    assert!(uri.contains("period=30"));
    assert!(uri.contains(&format!("secret={secret}")));
    assert!(uri.contains("issuer=sidekick-relay"));

    // 确认：缺 code → 400；错码 → 401。
    let response = server.handle(
        &post("/auth/totp/confirm", serde_json::json!({}), Some(&token))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let response = server.handle(
        &post(
            "/auth/totp/confirm",
            serde_json::json!({"code": "000000"}),
            Some(&token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "invalid_totp");

    // 正确码 → 启用并返回 10 个恢复码。
    let now_secs = clock.load(Ordering::SeqCst) / 1000;
    let code = totp_code(&secret, now_secs as u64).ok_or("应生成码")?;
    let response = server.handle(
        &post(
            "/auth/totp/confirm",
            serde_json::json!({"code": code}),
            Some(&token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    let codes = body["recovery_codes"].as_array().ok_or("缺恢复码")?;
    assert_eq!(codes.len(), 10);
    for code in codes {
        let text = code.as_str().ok_or("恢复码应为字符串")?;
        assert_eq!(text.len(), 10);
        assert!(
            text.chars()
                .all(|ch| "ABCDEFGHJKLMNPQRSTUVWXYZ23456789".contains(ch))
        );
    }
    // 无令牌对（非工单路径）。
    assert!(body.get("access_token").is_none());
    assert!(server.store.get_user_by_id("u1")?.totp_enabled);

    // 已启用后再注册 → 409。
    let response = server.handle(
        &post("/auth/totp/enroll", serde_json::json!({}), Some(&token))?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 409);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "totp_already_enabled");
    Ok(())
}

#[test]
fn confirm_requires_secret_first() -> TResult {
    let (server, _clock) = server_with(base_config(false))?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let token = access_token(&server, &user.id)?;
    let response = server.handle(
        &post(
            "/auth/totp/confirm",
            serde_json::json!({"code": "123456"}),
            Some(&token),
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "totp_not_enrolled");
    Ok(())
}

#[test]
fn mfa_verify_with_totp_and_recovery_codes() -> TResult {
    // 强制 TOTP：登录直接返回工单。
    let (server, clock) = server_with(base_config(true))?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let now = clock.load(Ordering::SeqCst);
    server
        .store
        .create_auth_code("code-1", &user.id, now + 60_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-1"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 202);
    let body = body_json(&response)?;
    let ticket = body["mfa_ticket"].as_str().ok_or("缺 ticket")?.to_owned();

    // 未启用 TOTP：验证被要求先注册（428）。
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket, "code": "123456"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 428);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "totp_enroll_required");

    // 用工单完成注册与确认，响应应同时下发令牌对。
    let response = server.handle(
        &post(
            "/auth/totp/enroll",
            serde_json::json!({"mfa_ticket": ticket}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let secret = body_json(&response)?["secret"]
        .as_str()
        .ok_or("缺 secret")?
        .to_owned();
    let code = totp_code(&secret, (now / 1000) as u64).ok_or("应生成码")?;
    let response = server.handle(
        &post(
            "/auth/totp/confirm",
            serde_json::json!({"mfa_ticket": ticket, "code": code}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["recovery_codes"].as_array().map(Vec::len), Some(10));
    assert_eq!(body["user_id"], "u1");
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    let recovery_codes: Vec<String> = body["recovery_codes"]
        .as_array()
        .ok_or("缺恢复码")?
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    // 工单已被消费。
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket, "code": code}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "invalid_ticket");

    // 下一轮登录：新工单 + 正确 TOTP（换到下一个时间步避免重放）。
    clock.fetch_add(30_000, Ordering::SeqCst);
    server
        .store
        .create_auth_code("code-2", &user.id, now + 120_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-2"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 202);
    let ticket2 = body_json(&response)?["mfa_ticket"]
        .as_str()
        .ok_or("缺 ticket")?
        .to_owned();
    // 缺参 → 400。
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket2}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    // 错码 → 401 + totp_failed 审计。
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket2, "code": "000000"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let events = server.store.list_audit_events(10, 0)?;
    assert!(events.iter().any(|event| event.event == "totp_failed"));
    // 正确 TOTP → 令牌对。
    let now_secs = clock.load(Ordering::SeqCst) / 1000;
    let code2 = totp_code(&secret, now_secs as u64).ok_or("应生成码")?;
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket2, "code": code2}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body = body_json(&response)?;
    assert_eq!(body["user_id"], "u1");
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    let events = server.store.list_audit_events(20, 0)?;
    assert!(events.iter().any(|event| event.event == "totp_verified"));

    // 恢复码登录（小写输入也可）：下一张工单。
    server
        .store
        .create_auth_code("code-3", &user.id, now + 180_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-3"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    let ticket3 = body_json(&response)?["mfa_ticket"]
        .as_str()
        .ok_or("缺 ticket")?
        .to_owned();
    let recovery = recovery_codes.first().ok_or("缺恢复码")?.to_lowercase();
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket3, "code": recovery}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let events = server.store.list_audit_events(30, 0)?;
    assert!(
        events
            .iter()
            .any(|event| event.event == "recovery_code_used")
    );
    // 同一恢复码不能再用。
    server
        .store
        .create_auth_code("code-4", &user.id, now + 240_000)?;
    let response = server.handle(
        &post(
            "/auth/token/exchange",
            serde_json::json!({"code": "code-4"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    let ticket4 = body_json(&response)?["mfa_ticket"]
        .as_str()
        .ok_or("缺 ticket")?
        .to_owned();
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": ticket4, "code": recovery}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    Ok(())
}

#[test]
fn verify_rejects_unknown_ticket_and_disabled_account() -> TResult {
    let (server, clock) = server_with(base_config(true))?;
    let user = server
        .store
        .upsert_github_user("u1", 42, "octocat", "Octo", "")?;
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": "ghost", "code": "123456"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 401);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "invalid_ticket");

    // 禁用账号：工单解析时返回 account_disabled。
    let now = clock.load(Ordering::SeqCst);
    server
        .store
        .create_mfa_ticket("t-disabled", &user.id, now + 60_000)?;
    server.store.set_user_disabled(&user.id, true)?;
    let response = server.handle(
        &post(
            "/auth/totp/verify",
            serde_json::json!({"mfa_ticket": "t-disabled", "code": "123456"}),
            None,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body = body_json(&response)?;
    assert_eq!(body["error"]["code"], "account_disabled");
    Ok(())
}
