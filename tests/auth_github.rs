//! GitHub OAuth：start 重定向、callback 换令牌与回跳。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::{AuthServer, append_query_param};
use sidekick_core::config::{RelayConfig, default_relay_config};
use sidekick_core::net::http::HttpRequest;
use sidekick_core::runtime::http::HttpResponse as TransportResponse;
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
    let server = AuthServer::new(config, store, SigningKey::from_bytes(&[5u8; 32]));
    Ok((server, clock))
}

fn github_config() -> RelayConfig {
    let mut config = default_relay_config();
    config.require_totp = false;
    config.public_url = "https://relay.example.com".to_owned();
    config.gh_client_id = "cid".to_owned();
    config.gh_client_secret = "csecret".to_owned();
    config
}

fn get_with_query(path: &str, query: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        ..Default::default()
    }
}

fn query_value(response: &sidekick_core::net::http::HttpResponse, name: &str) -> String {
    response
        .headers
        .iter()
        .find(|(header, _)| header == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

#[test]
fn start_validates_redirect_and_persists_state() -> TResult {
    let (server, _clock) = server_with(github_config())?;
    // 不在白名单的 redirect_uri → 400。
    let response = server.handle(
        &get_with_query(
            "/auth/github/start",
            "redirect_uri=https%3A%2F%2Fevil.example.com%2Fcb",
        ),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_redirect_uri");

    // 默认回跳 → 302 到 GitHub 授权页，state 已落库。
    let response = server.handle(&get_with_query("/auth/github/start", ""), "127.0.0.1:1");
    assert_eq!(response.status, 302);
    let location = query_value(&response, "Location");
    assert!(location.starts_with("https://github.com/login/oauth/authorize?"));
    assert!(location.contains("client_id=cid"));
    assert!(
        location
            .contains("redirect_uri=https%3A%2F%2Frelay.example.com%2Fauth%2Fgithub%2Fcallback")
    );
    assert!(location.contains("scope=read%3Auser"));
    let state = location
        .split("state=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .ok_or("缺 state")?
        .to_owned();
    // state 可被消费且返回默认回跳。
    let redirect = server.store.consume_oauth_state(&state)?;
    assert_eq!(redirect, "https://relay.example.com/auth/github/callback");

    // 自定义深链回跳也放行。
    let response = server.handle(
        &get_with_query(
            "/auth/github/start",
            "redirect_uri=sidekick%3A%2F%2Fauth%2Fcallback",
        ),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 302);
    Ok(())
}

type RecordedCall = (String, String, Vec<(String, String)>, Option<Vec<u8>>);

struct GitHubStub {
    calls: Arc<std::sync::Mutex<Vec<RecordedCall>>>,
    token_status: u16,
    token_body: String,
    user_status: u16,
    user_body: String,
}

impl GitHubStub {
    fn new(token_body: String, user_body: String) -> Self {
        Self {
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
            token_status: 200,
            token_body,
            user_status: 200,
            user_body,
        }
    }

    fn transport(&self) -> Arc<sidekick_core::auth::handlers::HttpTransportFn> {
        let calls = Arc::clone(&self.calls);
        let token_body = self.token_body.clone();
        let user_body = self.user_body.clone();
        let token_status = self.token_status;
        let user_status = self.user_status;
        Arc::new(move |request: &sidekick_core::runtime::http::HttpRequest| {
            if let Ok(mut guard) = calls.lock() {
                guard.push((
                    request.method.clone(),
                    request.url.clone(),
                    request.headers.clone(),
                    request.body.clone(),
                ));
            }
            let (status, body) = if request.url.ends_with("/login/oauth/access_token") {
                (token_status, token_body.as_bytes().to_vec())
            } else {
                (user_status, user_body.as_bytes().to_vec())
            };
            Ok(TransportResponse { status, body })
        })
    }
}

#[test]
fn callback_exchanges_code_and_logs_in() -> TResult {
    let (mut server, _clock) = server_with(github_config())?;
    let stub = GitHubStub::new(
        serde_json::json!({"access_token": "gh-token"}).to_string(),
        serde_json::json!({"id": 4242, "login": "octocat", "name": "Octo Cat", "avatar_url": "https://a/x.png"})
            .to_string(),
    );
    server.http_transport = Some(stub.transport());

    // 缺参 → 400。
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=abc"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    // 无效 state → 400。
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=abc&state=ghost"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_state");

    // 正常流程：默认回跳 → 直接返回令牌对。
    let now = server.store.now_ms();
    server.store.create_oauth_state(
        "state-1",
        "https://relay.example.com/auth/github/callback",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=gh-code&state=state-1"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert!(body["access_token"].is_string());
    assert!(body["refresh_token"].is_string());
    let user = server.store.get_user_by_gh_id(4242)?;
    assert_eq!(user.login, "octocat");
    assert_eq!(user.display_name, "Octo Cat");
    // 发出的两次请求：POST 换令牌（表单含 client_secret/code），GET /user 带 Bearer。
    let calls = stub.calls.lock().map_err(|_| "锁异常")?.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "POST");
    assert!(calls[0].1.ends_with("/login/oauth/access_token"));
    let form = String::from_utf8_lossy(calls[0].3.as_deref().unwrap_or(&[])).to_string();
    assert!(form.contains("client_id=cid"));
    assert!(form.contains("client_secret=csecret"));
    assert!(form.contains("code=gh-code"));
    assert_eq!(calls[1].0, "GET");
    assert!(calls[1].1.ends_with("/user"));
    assert!(
        calls[1]
            .2
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer gh-token")
    );
    // state 一次性：重复使用 → 400。
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=gh-code&state=state-1"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    Ok(())
}

#[test]
fn callback_redirects_for_deep_link_and_console() -> TResult {
    let (mut server, _clock) = server_with(github_config())?;
    let stub = GitHubStub::new(
        serde_json::json!({"access_token": "t"}).to_string(),
        serde_json::json!({"id": 77, "login": "octocat", "name": "", "avatar_url": ""}).to_string(),
    );
    server.http_transport = Some(stub.transport());
    let now = server.store.now_ms();
    // 深链回跳：302 且带 code 参数（先重置存储以复用 stub）。
    server.store.create_oauth_state(
        "state-deep",
        "sidekick://auth/callback?keep=1",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=c&state=state-deep"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 302);
    let location = query_value(&response, "Location");
    assert!(location.starts_with("sidekick://auth/callback?"));
    assert!(location.contains("code="));
    assert!(location.contains("keep=1"));
    // code 可换令牌。
    let code = location
        .split("code=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .ok_or("缺 code")?
        .to_owned();
    let response = server.handle(
        &HttpRequest {
            method: "POST".to_owned(),
            path: "/auth/token/exchange".to_owned(),
            body: serde_json::to_vec(&serde_json::json!({"code": code}))?,
            ..Default::default()
        },
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);

    // 管理界面回跳也走 302。
    server.store.create_oauth_state(
        "state-ui",
        "https://relay.example.com/admin/ui/login",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=c&state=state-ui"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 302);
    let location = query_value(&response, "Location");
    assert!(location.starts_with("https://relay.example.com/admin/ui/login?code="));
    Ok(())
}

#[test]
fn callback_rejects_disallowed_login_and_bad_exchange() -> TResult {
    let mut config = github_config();
    config.gh_allowed_logins = vec!["allowed-user".to_owned()];
    let (mut server, _clock) = server_with(config)?;
    let stub = GitHubStub::new(
        serde_json::json!({"access_token": "t"}).to_string(),
        serde_json::json!({"id": 88, "login": "intruder"}).to_string(),
    );
    server.http_transport = Some(stub.transport());
    let now = server.store.now_ms();
    server.store.create_oauth_state(
        "state-x",
        "https://relay.example.com/auth/github/callback",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=c&state=state-x"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "login_denied");
    let events = server.store.list_audit_events(10, 0)?;
    assert!(events.iter().any(|event| event.event == "login_denied"));

    // 交换失败（缺 access_token）→ 502。
    let bad_stub = GitHubStub::new(
        serde_json::json!({"error": "bad_verification_code"}).to_string(),
        "{}".to_owned(),
    );
    server.http_transport = Some(bad_stub.transport());
    server.store.create_oauth_state(
        "state-y",
        "https://relay.example.com/auth/github/callback",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=c&state=state-y"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 502);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "oauth_failed");

    // 用户响应非法（缺 id）→ 502。
    let bad_user = GitHubStub::new(
        serde_json::json!({"access_token": "t"}).to_string(),
        serde_json::json!({"login": "x"}).to_string(),
    );
    server.http_transport = Some(bad_user.transport());
    server.store.create_oauth_state(
        "state-z",
        "https://relay.example.com/auth/github/callback",
        now + 60_000,
    )?;
    let response = server.handle(
        &get_with_query("/auth/github/callback", "code=c&state=state-z"),
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 502);
    Ok(())
}

#[test]
fn append_query_param_sorts_and_replaces() {
    assert_eq!(
        append_query_param("sidekick://auth/callback", "code", "abc"),
        "sidekick://auth/callback?code=abc"
    );
    assert_eq!(
        append_query_param("sidekick://auth/callback?keep=1&code=old", "code", "new"),
        "sidekick://auth/callback?code=new&keep=1"
    );
    assert_eq!(
        append_query_param("https://x/cb?a=b", "code", "c"),
        "https://x/cb?a=b&code=c"
    );
    let _ = BTreeMap::<String, String>::new();
}
