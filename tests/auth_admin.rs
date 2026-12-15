//! 管理员接口：用户聚合、审计分页、14 天直方图与禁用用户。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use ed25519_dalek::SigningKey;
use sidekick_core::auth::handlers::{AuthServer, bucket_audit_days};
use sidekick_core::config::{RelayConfig, default_relay_config};
use sidekick_core::net::http::HttpRequest;
use sidekick_core::store::{AuditEventCount, Store};

type TResult = Result<(), Box<dyn std::error::Error>>;

const DAY_MS: i64 = 86_400_000;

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
    let server = AuthServer::new(config, store, SigningKey::from_bytes(&[13u8; 32]));
    Ok((server, clock))
}

fn admin_config() -> RelayConfig {
    let mut config = default_relay_config();
    config.require_totp = false;
    config.admin_logins = vec!["boss".to_owned()];
    config
}

fn access_for(server: &AuthServer, user_id: &str) -> Result<String, Box<dyn std::error::Error>> {
    let response = server.issue_token_pair(user_id, "");
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    Ok(body["access_token"].as_str().ok_or("缺 access")?.to_owned())
}

fn request(
    method: &str,
    path: &str,
    query: &str,
    body: Option<serde_json::Value>,
    token: &str,
) -> Result<HttpRequest, Box<dyn std::error::Error>> {
    let mut request = HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        ..Default::default()
    };
    if let Some(body) = body {
        request.body = serde_json::to_vec(&body)?;
    }
    request
        .headers
        .insert("authorization".to_owned(), format!("Bearer {token}"));
    Ok(request)
}

#[test]
fn admin_users_requires_privilege_and_aggregates() -> TResult {
    let (mut server, _clock) = server_with(admin_config())?;
    let boss = server
        .store
        .upsert_github_user("u-boss", 1, "boss", "Boss", "https://a/b.png")?;
    let user = server
        .store
        .upsert_github_user("u-1", 2, "octocat", "Octo", "")?;
    let boss_token = access_for(&server, &boss.id)?;
    let user_token = access_for(&server, &user.id)?;

    // 非管理员 → 403。
    let response = server.handle(
        &request("GET", "/admin/users", "", None, &user_token)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["error"]["code"], "forbidden");

    // 给 octocat 制造两条审计事件。
    server
        .store
        .add_audit_event(&user.id, "", "login_oauth", "octocat", "1.2.3.4")?;
    server
        .store
        .add_audit_event(&user.id, "", "device_revoked", "", "1.2.3.4")?;

    let response = server.handle(
        &request("GET", "/admin/users", "", None, &boss_token)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let users = body["users"].as_array().ok_or("缺 users")?;
    assert_eq!(users.len(), 2);
    let octo = users
        .iter()
        .find(|item| item["login"] == "octocat")
        .ok_or("缺 octocat")?;
    assert_eq!(octo["id"], "u-1");
    assert_eq!(octo["gh_id"], 2);
    assert_eq!(octo["display_name"], "Octo");
    assert_eq!(octo["totp_enabled"], false);
    assert_eq!(octo["audit_events"], 2);
    assert_eq!(octo["last_seen_at"], 1_700_000_000_000i64);
    assert!(octo.get("avatar_url").is_none(), "空头像应省略");
    let boss_view = users
        .iter()
        .find(|item| item["login"] == "boss")
        .ok_or("缺 boss")?;
    assert_eq!(boss_view["avatar_url"], "https://a/b.png");
    assert_eq!(boss_view["audit_events"], 0);
    assert!(boss_view.get("last_seen_at").is_none());
    let _ = &mut server;
    Ok(())
}

#[test]
fn admin_audit_paging_and_stats() -> TResult {
    let (server, clock) = server_with(admin_config())?;
    let boss = server
        .store
        .upsert_github_user("u-boss", 1, "boss", "Boss", "")?;
    let token = access_for(&server, &boss.id)?;
    let now = clock.load(Ordering::SeqCst);
    // 今天：3 条（1 条负面）；昨天：1 条（负面）；5 天前：1 条。
    server
        .store
        .add_audit_event("", "", "login_oauth", "", "")?;
    server
        .store
        .add_audit_event(&boss.id, "", "refresh_replay", "", "")?;
    server
        .store
        .add_audit_event(&boss.id, "", "device_revoked", "", "")?;
    server
        .store
        .add_audit_event("", "", "totp_failed", "", "")?;
    let response = server.handle(
        &request("GET", "/admin/audit", "limit=2&offset=0", None, &token)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let events = body["events"].as_array().ok_or("缺 events")?;
    assert_eq!(events.len(), 2, "limit=2 只取两条");
    assert_eq!(events[0]["event"], "totp_failed", "最新优先");
    assert_eq!(events[1]["event"], "device_revoked");
    assert!(events[0].get("user_id").is_none(), "空 user_id 应省略");
    assert_eq!(events[1]["user_id"], "u-boss");
    assert!(events[1].get("detail").is_none());

    // 直方图：时间未拨动，查看今天的桶。
    let _ = now;
    let response = server.handle(
        &request("GET", "/admin/audit/stats", "days=7", None, &token)?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    let days = body["days"].as_array().ok_or("缺 days")?;
    assert_eq!(days.len(), 7);
    // 今天桶（index 6）应有 4 条事件，其中 refresh_replay/device_revoked/totp_failed 为负面。
    assert_eq!(days[6]["total"], 4);
    assert_eq!(days[6]["negative"], 3);
    assert_eq!(days[6]["day_start"].as_i64(), Some((now / DAY_MS) * DAY_MS));
    // 非法 days 回落 14。
    for query in ["", "days=0", "days=999", "days=abc"] {
        let response = server.handle(
            &request("GET", "/admin/audit/stats", query, None, &token)?,
            "127.0.0.1:1",
        );
        let body: serde_json::Value = serde_json::from_slice(&response.body)?;
        assert_eq!(
            body["days"].as_array().map(Vec::len),
            Some(14),
            "query={query}"
        );
    }
    Ok(())
}

#[test]
fn audit_bucketing_helper() {
    let from = 1_000_000i64 / DAY_MS * DAY_MS;
    let rows = vec![
        AuditEventCount {
            ts: from + 10,
            event: "login_oauth".to_owned(),
        },
        AuditEventCount {
            ts: from + DAY_MS + 5,
            event: "totp_failed".to_owned(),
        },
        AuditEventCount {
            ts: from - 10,
            event: "old".to_owned(),
        },
        AuditEventCount {
            ts: from + 10 * DAY_MS,
            event: "far".to_owned(),
        },
    ];
    let buckets = bucket_audit_days(&rows, from, 3);
    assert_eq!(buckets.len(), 3);
    assert_eq!(buckets[0].day_start, from);
    assert_eq!(buckets[0].total, 1);
    assert_eq!(buckets[0].negative, 0);
    assert_eq!(buckets[1].total, 1);
    assert_eq!(buckets[1].negative, 1);
    assert_eq!(buckets[2].total, 0);
    assert_eq!(buckets[1].day_start, from + DAY_MS);
}

#[test]
fn patch_user_disables_and_revokes_devices() -> TResult {
    let (mut server, _clock) = server_with(admin_config())?;
    let boss = server
        .store
        .upsert_github_user("u-boss", 1, "boss", "Boss", "")?;
    let target = server
        .store
        .upsert_github_user("u-2", 2, "octocat", "Octo", "")?;
    let boss_token = access_for(&server, &boss.id)?;
    let user_token = access_for(&server, &target.id)?;
    let now = server.store.now_ms();
    for (id, kind) in [("dev-1", "phone"), ("dev-2", "bridge")] {
        server.store.create_device(sidekick_core::store::Device {
            id: id.to_owned(),
            user_id: target.id.clone(),
            kind: kind.to_owned(),
            name: id.to_owned(),
            pubkey: "pk".to_owned(),
            enroll_state: "approved".to_owned(),
            push_endpoint: String::new(),
            push_kind: String::new(),
            created_at: now,
            last_seen_at: now,
            revoked_at: None,
        })?;
    }

    // 非管理员 → 403。
    let response = server.handle(
        &request(
            "PATCH",
            "/admin/users/u-2",
            "",
            Some(serde_json::json!({"disabled": true})),
            &user_token,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 403);
    // 缺 disabled → 400；未知用户 → 404。
    let response = server.handle(
        &request(
            "PATCH",
            "/admin/users/u-2",
            "",
            Some(serde_json::json!({})),
            &boss_token,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 400);
    let response = server.handle(
        &request(
            "PATCH",
            "/admin/users/ghost",
            "",
            Some(serde_json::json!({"disabled": true})),
            &boss_token,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 404);

    // 禁用：回调两台设备各一次，审计落库。
    let revoked_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&revoked_count);
    server.on_device_revoked = Some(Arc::new(move |_: &str| {
        counter.fetch_add(1, Ordering::SeqCst);
    }));
    let response = server.handle(
        &request(
            "PATCH",
            "/admin/users/u-2",
            "",
            Some(serde_json::json!({"disabled": true})),
            &boss_token,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&response.body)?;
    assert_eq!(body["ok"], true);
    assert!(server.store.get_user_by_id("u-2")?.disabled_at.is_some());
    assert_eq!(revoked_count.load(Ordering::SeqCst), 2);
    let events = server.store.list_audit_events(10, 0)?;
    assert!(events.iter().any(|event| {
        event.event == "admin_user_patched" && event.detail == "u-2:disabled=true"
    }));

    // 重新启用不触发吊销回调。
    let response = server.handle(
        &request(
            "PATCH",
            "/admin/users/u-2",
            "",
            Some(serde_json::json!({"disabled": false})),
            &boss_token,
        )?,
        "127.0.0.1:1",
    );
    assert_eq!(response.status, 200);
    assert!(server.store.get_user_by_id("u-2")?.disabled_at.is_none());
    assert_eq!(revoked_count.load(Ordering::SeqCst), 2);
    Ok(())
}
