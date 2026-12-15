//! 认证 HTTP 纯逻辑：错误响应、请求 id、静默路径、开发登录与授权跳转。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use sidekick_core::auth::http::{
    default_redirect_uri, dev_login_available, encode_query, github_authorize_url,
    has_proxy_headers, is_quiet_path, json_error, query_escape, relay_info_body,
    request_id_from_header,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn json_error_shape_matches_baseline() -> TResult {
    let response = json_error(400, "invalid_redirect_uri", "redirect_uri not allowlisted")
        .map_err(|e| e.to_string())?;
    assert_eq!(response.status, 400);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_redirect_uri");
    assert_eq!(body["error"]["message"], "redirect_uri not allowlisted");
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "Content-Type" && value == "application/json")
    );
    Ok(())
}

#[test]
fn request_id_reuse_and_generation() {
    assert_eq!(request_id_from_header(Some(" abc "), "gen"), "abc");
    assert_eq!(request_id_from_header(Some(""), "gen"), "gen");
    assert_eq!(request_id_from_header(None, "gen"), "gen");
    assert_eq!(request_id_from_header(Some("   "), "gen"), "gen");
    // 超过 64 字符则重新生成。
    let long = "x".repeat(65);
    assert_eq!(request_id_from_header(Some(&long), "gen"), "gen");
    let exact = "y".repeat(64);
    assert_eq!(request_id_from_header(Some(&exact), "gen"), exact);
}

#[test]
fn quiet_paths_cover_static_assets() {
    assert!(is_quiet_path("/admin/ui/_next/static/chunk.js"));
    assert!(is_quiet_path("/admin/ui/favicon.ico"));
    assert!(is_quiet_path("/admin/ui/icon-192.png"));
    assert!(is_quiet_path("/admin/ui/apple-icon.png"));
    assert!(!is_quiet_path("/admin/ui/index.html"));
    assert!(!is_quiet_path("/admin/users"));
    assert!(!is_quiet_path("/admin/ui/_nextish/x"));
}

#[test]
fn proxy_headers_and_dev_login() {
    let mut headers = BTreeMap::new();
    assert!(!has_proxy_headers(&headers));
    headers.insert("x-forwarded-for".to_owned(), "1.2.3.4".to_owned());
    assert!(has_proxy_headers(&headers));
    let mut headers = BTreeMap::new();
    headers.insert("x-real-ip".to_owned(), "1.2.3.4".to_owned());
    assert!(has_proxy_headers(&headers));
    let mut headers = BTreeMap::new();
    headers.insert("forwarded".to_owned(), "for=1.2.3.4".to_owned());
    assert!(has_proxy_headers(&headers));
    let mut headers = BTreeMap::new();
    headers.insert("x-forwarded-host".to_owned(), "relay".to_owned());
    assert!(has_proxy_headers(&headers));
    // 空值不算。
    let mut headers = BTreeMap::new();
    headers.insert("x-real-ip".to_owned(), "  ".to_owned());
    assert!(!has_proxy_headers(&headers));

    // 开关关闭一律不可用。
    assert!(!dev_login_available(false, "127.0.0.1", "127.0.0.1:5000"));
    // 回环 socket + 回环 client。
    assert!(dev_login_available(true, "127.0.0.1", "127.0.0.1:5000"));
    assert!(dev_login_available(true, "::1", "[::1]:5000"));
    assert!(dev_login_available(true, "", "127.0.0.1:5000"));
    // 无法解析的 client IP 也放行（回环 socket）。
    assert!(dev_login_available(true, "unknown", "127.0.0.1:1"));
    // 非回环 socket 拒绝。
    assert!(!dev_login_available(true, "127.0.0.1", "10.0.0.5:5000"));
    assert!(!dev_login_available(
        true,
        "127.0.0.1",
        "relay.example.com:5000"
    ));
    assert!(!dev_login_available(true, "127.0.0.1", "not-an-address"));
    // 伪造的转发头解析成非回环 client IP 时拒绝。
    assert!(!dev_login_available(true, "203.0.113.9", "127.0.0.1:5000"));
    assert!(!dev_login_available(true, "::2", "::1"));
}

#[test]
fn relay_info_and_urls() -> TResult {
    let body = relay_info_body("https://relay.example.com/", true, false);
    assert_eq!(body["public_url"], "https://relay.example.com");
    assert_eq!(body["require_totp"], true);
    assert_eq!(body["dev_login"], false);

    assert_eq!(query_escape("read:user"), "read%3Auser");
    assert_eq!(query_escape("a b"), "a+b");
    assert_eq!(query_escape("safe-_.~"), "safe-_.~");
    assert_eq!(query_escape("中"), "%E4%B8%AD");
    assert_eq!(encode_query(&[("b", "2"), ("a", "x y")]), "a=x+y&b=2");

    let url = github_authorize_url(
        "https://relay.example.com/",
        "https://github.com/",
        "cid-1",
        "state-9",
        "",
    );
    assert_eq!(
        url,
        "https://github.com/login/oauth/authorize?client_id=cid-1&redirect_uri=https%3A%2F%2Frelay.example.com%2Fauth%2Fgithub%2Fcallback&scope=read%3Auser&state=state-9"
    );
    assert_eq!(
        default_redirect_uri("https://relay.example.com/", ""),
        "https://relay.example.com/auth/github/callback"
    );
    assert_eq!(
        default_redirect_uri("https://relay.example.com", "sidekick://auth/callback"),
        "sidekick://auth/callback"
    );
    Ok(())
}
