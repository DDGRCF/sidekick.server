//! 开发免登录：回环限制、代理头拒绝与用户创建。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::config::{RelayConfig, default_relay_config};
use sidekick_core::net::http::HttpRequest;
use sidekick_core::store::Store;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn server_with(
    dev_login: bool,
    admin_logins: Vec<String>,
) -> Result<AuthServer, Box<dyn std::error::Error>> {
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let store = Store::open(
        std::path::Path::new(":memory:"),
        Arc::new(move || clock.load(Ordering::SeqCst)),
    )?;
    store.migrate()?;
    let mut config: RelayConfig = default_relay_config();
    config.require_totp = false;
    config.dev_login = dev_login;
    config.admin_logins = admin_logins;
    Ok(AuthServer::new(
        config,
        store,
        SigningKey::from_bytes(&[17u8; 32]),
    ))
}

fn post_dev_login() -> HttpRequest {
    HttpRequest {
        method: "POST".to_owned(),
        path: "/auth/dev/login".to_owned(),
        ..Default::default()
    }
}

#[test]
fn dev_login_requires_switch_and_loopback() -> TResult {
    // 开关关闭 → 403。
    let server = server_with(false, Vec::new())?;
    let response = server.handle(&post_dev_login(), "127.0.0.1:5555");
    assert_eq!(response.status, 403);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "dev_login_disabled");

    // 开关打开 + 回环 → 200，默认账号 dev。
    let server = server_with(true, Vec::new())?;
    let response = server.handle(&post_dev_login(), "127.0.0.1:5555");
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let user_id = body["user_id"].as_str().ok_or("缺 user_id")?;
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    let user = server.store.get_user_by_id(user_id)?;
    assert_eq!(user.login, "dev");
    assert_eq!(user.display_name, "dev");
    let events = server.store.list_audit_events(10, 0)?;
    assert!(
        events
            .iter()
            .any(|event| event.event == "dev_login" && event.detail == "dev")
    );

    // 指定管理员时用第一个管理员登录名，且该用户可访问管理员接口。
    let server = server_with(true, vec!["boss".to_owned()])?;
    let response = server.handle(&post_dev_login(), "[::1]:5555");
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let token = body["access_token"].as_str().ok_or("缺 access")?.to_owned();
    assert_eq!(
        server
            .store
            .get_user_by_id(body["user_id"].as_str().ok_or("缺 id")?)?
            .login,
        "boss"
    );
    let mut request = HttpRequest {
        method: "GET".to_owned(),
        path: "/admin/users".to_owned(),
        ..Default::default()
    };
    request
        .headers
        .insert("authorization".to_owned(), format!("Bearer {token}"));
    let response = server.handle(&request, "127.0.0.1:1");
    assert_eq!(response.status, 200);
    Ok(())
}

#[test]
fn dev_login_rejects_proxies_and_remote_clients() -> TResult {
    let server = server_with(true, Vec::new())?;
    // 任意代理头 → 403 dev_login_proxied。
    for header in [
        "x-forwarded-for",
        "x-real-ip",
        "forwarded",
        "x-forwarded-host",
    ] {
        let mut request = post_dev_login();
        request
            .headers
            .insert(header.to_owned(), "127.0.0.1".to_owned());
        let response = server.handle(&request, "127.0.0.1:5555");
        assert_eq!(response.status, 403, "{header}");
        let body: serde_json::Value = serde_json::from_slice(&response.body)?;
        assert_eq!(body["error"]["code"], "dev_login_proxied");
    }
    // 非回环 socket 对端 → 403。
    let response = server.handle(&post_dev_login(), "10.0.0.5:5555");
    assert_eq!(response.status, 403);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "dev_login_disabled");
    // 回环 socket 但客户端 IP 非回环 → 403。
    let mut request = post_dev_login();
    request
        .headers
        .insert("x-real-ip".to_owned(), "203.0.113.9".to_owned());
    let response = server.handle(&request, "127.0.0.1:5555");
    assert_eq!(response.status, 403);
    Ok(())
}
