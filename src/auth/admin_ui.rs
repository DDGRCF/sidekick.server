//! 管理端静态界面（`/admin/ui/*`）。
//!
//! 基线把 Next.js 静态导出嵌进 Go 二进制；Rust 侧目前不打包前端资源，
//! 因此所有请求都返回「未构建」说明页（与基线在缺少 `dist` 时的行为一致）。
//! 这里不读文件系统，路径穿越不会泄露主机文件。

use crate::auth::server::ADMIN_UI_BASE_PATH;
use crate::net::http::HttpResponse;

/// `dist` 缺失时返回的说明页（与基线文案一致）。
const NOT_BUILT_PAGE: &str = r#"<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8"><title>admin UI 未构建</title>
<style>body{font:14px/1.6 system-ui,sans-serif;max-width:40rem;margin:12vh auto;padding:0 1.5rem;color:#111}
code{background:#f4f4f5;padding:.15em .35em;border-radius:.3em}</style></head>
<body><h1>admin UI 未构建</h1>
<p>这个 relay 二进制里没有打包管理界面。在 <code>app/server</code> 下执行：</p>
<p><code>make admin-ui</code></p>
<p>然后重新构建 relay。</p></body></html>"#;

/// 是否属于管理端静态界面（`/admin/ui` 或其后代路径）。
pub fn is_admin_ui_path(path: &str) -> bool {
    path == ADMIN_UI_BASE_PATH
        || path
            .strip_prefix(ADMIN_UI_BASE_PATH)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 处理一个管理端静态请求；当前统一返回「未构建」说明页。
pub fn serve(_path: &str) -> HttpResponse {
    HttpResponse {
        status: 200,
        headers: vec![(
            "Content-Type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        )],
        body: NOT_BUILT_PAGE.as_bytes().to_vec(),
    }
}
