//! 认证服务纯逻辑：路由表、重定向白名单、Bearer 提取与 TOTP。
#![forbid(unsafe_code)]

use sidekick_core::auth::server::{
    RateLimit, TotpReplayGuard, allowed_redirect_uri, base32_decode, bearer_token,
    is_browser_redirect, match_route, routes, totp_code, validate_totp,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// RFC 6238 测试密钥：ASCII "12345678901234567890" 的 base32。
const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

#[test]
fn routes_match_method_and_params() -> TResult {
    assert_eq!(routes().len(), 29);

    let matched = match_route("POST", "/auth/totp/verify").ok_or("应命中")?;
    assert_eq!(matched.route.handler, "handle_totp_verify");
    assert_eq!(matched.route.rate_limit, RateLimit::Group);
    assert!(matched.params.is_empty());

    // 参数路由。
    let matched = match_route("PUT", "/devices/abc-123/push").ok_or("应命中")?;
    assert_eq!(matched.route.handler, "handle_set_device_push");
    assert_eq!(
        matched.params,
        vec![("id".to_owned(), "abc-123".to_owned())]
    );
    let matched = match_route("DELETE", "/devices/abc-123/push").ok_or("应命中")?;
    assert_eq!(matched.route.handler, "handle_clear_device_push");
    let matched = match_route("POST", "/devices/abc-123/push/test").ok_or("应命中")?;
    assert_eq!(matched.route.handler, "handle_test_device_push");
    assert_eq!(matched.route.rate_limit, RateLimit::Group);

    // 方法不符、路径不符、空参数。
    assert!(match_route("GET", "/auth/totp/verify").is_none());
    assert!(match_route("GET", "/nope").is_none());
    assert!(match_route("DELETE", "/devices//push").is_none());

    // 鉴权与管理员标记。
    let admin = match_route("PATCH", "/admin/users/u1").ok_or("应命中")?;
    assert!(admin.route.auth && admin.route.admin);
    assert_eq!(admin.params, vec![("id".to_owned(), "u1".to_owned())]);
    let ws = match_route("GET", "/ws/device").ok_or("应命中")?;
    assert!(ws.route.auth && !ws.route.admin);
    // 登录接口是双层限流且无需鉴权。
    let dev_login = match_route("POST", "/auth/dev/login").ok_or("应命中")?;
    assert_eq!(dev_login.route.rate_limit, RateLimit::Double);
    assert!(!dev_login.route.auth);
    Ok(())
}

#[test]
fn redirect_whitelist_rules() {
    let public = "https://relay.example.com/";
    // 空与深链。
    assert!(allowed_redirect_uri(public, ""));
    assert!(allowed_redirect_uri(public, "sidekick://auth/callback"));
    assert!(allowed_redirect_uri(public, "sidekick://anything/here"));
    assert!(!allowed_redirect_uri(public, "sidekick://"));
    // 自身回调与设备批准页。
    assert!(allowed_redirect_uri(
        public,
        "https://relay.example.com/auth/github/callback"
    ));
    assert!(allowed_redirect_uri(
        public,
        "https://relay.example.com/auth/device/approve"
    ));
    assert!(allowed_redirect_uri(
        public,
        "https://relay.example.com/admin/ui/users"
    ));
    // 其它一律拒绝。
    assert!(!allowed_redirect_uri(
        public,
        "https://relay.example.com/admin"
    ));
    assert!(!allowed_redirect_uri(
        public,
        "https://evil.example.com/auth/github/callback"
    ));
    assert!(!allowed_redirect_uri(
        "",
        "https://relay.example.com/auth/github/callback"
    ));
    assert!(!allowed_redirect_uri(public, "javascript:alert(1)"));

    // 浏览器回跳只包含设备批准页与管理界面。
    assert!(is_browser_redirect(
        public,
        "https://relay.example.com/auth/device/approve"
    ));
    assert!(is_browser_redirect(
        public,
        "https://relay.example.com/admin/ui/login"
    ));
    assert!(!is_browser_redirect(
        public,
        "https://relay.example.com/auth/github/callback"
    ));
    assert!(!is_browser_redirect(
        "",
        "https://relay.example.com/auth/device/approve"
    ));
}

#[test]
fn extracts_bearer_tokens() {
    assert_eq!(bearer_token("Bearer abc.def"), Some("abc.def"));
    assert_eq!(bearer_token("Bearer   abc  "), Some("abc"));
    assert_eq!(bearer_token("Bearer "), None);
    assert_eq!(bearer_token("bearer abc"), None);
    assert_eq!(bearer_token("Basic abc"), None);
    assert_eq!(bearer_token(""), None);
}

#[test]
fn decodes_base32() -> TResult {
    assert_eq!(
        base32_decode("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ").as_deref(),
        Some(&b"12345678901234567890"[..])
    );
    // 小写、空格、连字符与填充被忽略。
    assert_eq!(
        base32_decode("gezd gnbv-gy3t qojq====").as_deref(),
        Some(&b"1234567890"[..])
    );
    // 非法字符。
    assert!(base32_decode("ABC1").is_none());
    assert!(base32_decode("ABC8").is_none());
    Ok(())
}

#[test]
fn totp_matches_rfc_6238_vectors() -> TResult {
    // RFC 6238 附录 B（8 位码取末 6 位）。
    for (timestamp, suffix) in [
        (59u64, "287082"),
        (1_111_111_109, "081804"),
        (1_111_111_111, "050471"),
        (1_234_567_890, "005924"),
        (2_000_000_000, "279037"),
    ] {
        let code = totp_code(RFC_SECRET, timestamp).ok_or("应生成")?;
        assert_eq!(code, suffix, "t={timestamp}");
        assert!(validate_totp(RFC_SECRET, &code, timestamp));
    }
    // ±1 窗口（30 秒）容忍。
    let code = totp_code(RFC_SECRET, 1_111_111_109).ok_or("应生成")?;
    assert!(validate_totp(RFC_SECRET, &code, 1_111_111_109 + 30));
    assert!(validate_totp(RFC_SECRET, &code, 1_111_111_109 - 30));
    assert!(!validate_totp(RFC_SECRET, &code, 1_111_111_109 + 90));
    // 格式与空密钥。
    assert!(!validate_totp(RFC_SECRET, "12345", 59));
    assert!(!validate_totp(RFC_SECRET, "abcdef", 59));
    assert!(!validate_totp("", "287082", 59));
    assert!(!validate_totp(RFC_SECRET, "000000", 59));
    assert!(totp_code("", 59).is_none());
    Ok(())
}

#[test]
fn totp_replay_guard_blocks_reuse() {
    let mut guard = TotpReplayGuard::new();
    let code = {
        let Some(code) = totp_code(RFC_SECRET, 59) else {
            return;
        };
        code
    };
    assert!(guard.verify("u1", RFC_SECRET, &code, 59));
    // 同一时间步重放被拒。
    assert!(!guard.verify("u1", RFC_SECRET, &code, 59));
    // 更早的时间步也拒（已用时间步 >= 当前）。
    assert!(!guard.verify("u1", RFC_SECRET, &code, 30));
    // 另一个用户独立记录。
    assert!(guard.verify("u2", RFC_SECRET, &code, 59));
    // 新时间步允许。
    let Some(next) = totp_code(RFC_SECRET, 89) else {
        return;
    };
    assert!(guard.verify("u1", RFC_SECRET, &next, 89));
    // 错误的码不会推进记录。
    assert!(!guard.verify("u3", RFC_SECRET, "000000", 59));
    let Some(still_valid) = totp_code(RFC_SECRET, 59) else {
        return;
    };
    assert!(guard.verify("u3", RFC_SECRET, &still_valid, 59));
}
