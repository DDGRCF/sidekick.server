//! 管理端静态界面：未构建说明页、方法无关与路由边界。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::AuthServer;
use sidekick_core::config::default_relay_config;
use sidekick_core::net::http::HttpRequest;
use sidekick_core::store::Store;

type TResult = Result<(), Box<dyn std::error::Error>>;

fn server() -> Result<AuthServer, Box<dyn std::error::Error>> {
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let store = Store::open(
        std::path::Path::new(":memory:"),
        Arc::new(move || clock.load(Ordering::SeqCst)),
    )?;
    store.migrate()?;
    Ok(AuthServer::new(
        default_relay_config(),
        store,
        SigningKey::from_bytes(&[41u8; 32]),
    ))
}

fn request(method: &str, path: &str) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        ..Default::default()
    }
}

fn header<'a>(response: &'a sidekick_core::net::http::HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

#[test]
fn admin_ui_serves_not_built_page_for_any_path() -> TResult {
    let server = server()?;
    for path in [
        "/admin/ui",
        "/admin/ui/",
        "/admin/ui/index.html",
        "/admin/ui/assets/app.js",
        "/admin/ui/../etc/passwd",
    ] {
        let response = server.handle(&request("GET", path), "127.0.0.1:1");
        assert_eq!(response.status, 200, "path={path}");
        assert!(
            header(&response, "content-type").is_some_and(|value| value.starts_with("text/html")),
            "path={path} 应返回 HTML"
        );
        let body = String::from_utf8_lossy(&response.body);
        assert!(body.contains("admin UI 未构建"), "path={path}");
        // 请求号回显不影响静态资源。
        assert!(header(&response, "x-request-id").is_some());
    }
    Ok(())
}

#[test]
fn admin_ui_path_prefix_boundary_and_methods() -> TResult {
    let server = server()?;
    // 前缀之外的 /admin/uix 不是静态界面。
    let response = server.handle(&request("GET", "/admin/uix"), "127.0.0.1:1");
    assert_eq!(response.status, 404);
    // 静态服务不区分方法。
    for method in ["GET", "HEAD", "POST"] {
        let response = server.handle(&request(method, "/admin/ui/"), "127.0.0.1:1");
        assert_eq!(response.status, 200, "method={method}");
    }
    Ok(())
}
