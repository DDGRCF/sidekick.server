//! 管理接口、审计事件聚合与用户状态。
use super::{
    AuthContext, AuthServer, HttpRequest, HttpResponse, StoreError, client_ip, error_response,
    json_body, json_response,
};

/// 审计直方图里视作「负面」的事件名（控制台标红用）。
pub const NEGATIVE_EVENTS: &[&str] = &[
    "login_denied",
    "account_disabled",
    "device_revoked",
    "device_revoke",
    "refresh_replay",
    "totp_failed",
    "admin_user_patched",
    "device_code_denied",
];

/// 一天的审计活动桶。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuditDaily {
    /// 当天零点（Unix 毫秒）。
    pub day_start: i64,
    /// 事件总数。
    pub total: i64,
    /// 负面事件数。
    pub negative: i64,
}

/// 审计事件 JSON（与基线 `store.AuditEvent` 标签一致）。
pub fn audit_event_json(event: &crate::store::AuditEvent) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("id".to_owned(), serde_json::Value::from(event.id));
    if !event.user_id.is_empty() {
        object.insert(
            "user_id".to_owned(),
            serde_json::Value::String(event.user_id.clone()),
        );
    }
    if !event.device_id.is_empty() {
        object.insert(
            "device_id".to_owned(),
            serde_json::Value::String(event.device_id.clone()),
        );
    }
    object.insert(
        "event".to_owned(),
        serde_json::Value::String(event.event.clone()),
    );
    if !event.detail.is_empty() {
        object.insert(
            "detail".to_owned(),
            serde_json::Value::String(event.detail.clone()),
        );
    }
    if !event.ip.is_empty() {
        object.insert("ip".to_owned(), serde_json::Value::String(event.ip.clone()));
    }
    object.insert("ts".to_owned(), serde_json::Value::from(event.ts));
    serde_json::Value::Object(object)
}

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// 把审计事件按天分桶（`from_day_start` 为第一天零点，UTC；超出范围的行忽略）。
pub fn bucket_audit_days(
    rows: &[crate::store::AuditEventCount],
    from_day_start: i64,
    days: usize,
) -> Vec<AuditDaily> {
    let mut buckets: Vec<AuditDaily> = (0..days)
        .map(|index| AuditDaily {
            day_start: from_day_start + DAY_MS * index as i64,
            total: 0,
            negative: 0,
        })
        .collect();
    for row in rows {
        let offset = (row.ts - from_day_start).div_euclid(DAY_MS);
        if offset < 0 || offset >= days as i64 {
            continue;
        }
        let bucket = &mut buckets[offset as usize];
        bucket.total += 1;
        if NEGATIVE_EVENTS.iter().any(|name| *name == row.event) {
            bucket.negative += 1;
        }
    }
    buckets
}

impl AuthServer {
    fn decoded_query(request: &HttpRequest, key: &str) -> Option<String> {
        request
            .query_params()
            .into_iter()
            .find(|(name, _)| crate::auth::http::query_unescape(name) == key)
            .map(|(_, value)| crate::auth::http::query_unescape(&value))
    }

    /// `GET /admin/users`：用户列表 + 每用户审计足迹。
    pub fn handle_admin_users(&self, auth: Option<&AuthContext>) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let _ = auth;
        let Ok(users) = self.store.list_users() else {
            return error_response(500, "internal", "failed to list users");
        };
        let Ok(activity) = self.store.user_activity_by_user() else {
            return error_response(500, "internal", "failed to aggregate user activity");
        };
        let views: Vec<serde_json::Value> = users
            .iter()
            .map(|user| {
                let mut object = serde_json::Map::new();
                object.insert("id".to_owned(), serde_json::Value::String(user.id.clone()));
                object.insert("gh_id".to_owned(), serde_json::Value::from(user.gh_id));
                object.insert(
                    "login".to_owned(),
                    serde_json::Value::String(user.login.clone()),
                );
                object.insert(
                    "display_name".to_owned(),
                    serde_json::Value::String(user.display_name.clone()),
                );
                if !user.avatar_url.is_empty() {
                    object.insert(
                        "avatar_url".to_owned(),
                        serde_json::Value::String(user.avatar_url.clone()),
                    );
                }
                object.insert(
                    "totp_enabled".to_owned(),
                    serde_json::Value::Bool(user.totp_enabled),
                );
                if let Some(disabled_at) = user.disabled_at {
                    object.insert(
                        "disabled_at".to_owned(),
                        serde_json::Value::from(disabled_at),
                    );
                }
                object.insert(
                    "created_at".to_owned(),
                    serde_json::Value::from(user.created_at),
                );
                let mut last_seen_at = 0i64;
                let mut audit_events = 0i64;
                if let Some(stats) = activity.get(&user.id) {
                    last_seen_at = stats.last_seen;
                    audit_events = stats.events;
                }
                if last_seen_at != 0 {
                    object.insert(
                        "last_seen_at".to_owned(),
                        serde_json::Value::from(last_seen_at),
                    );
                }
                object.insert(
                    "audit_events".to_owned(),
                    serde_json::Value::from(audit_events),
                );
                serde_json::Value::Object(object)
            })
            .collect();
        json_response(200, &serde_json::json!({ "users": views }))
    }

    /// `GET /admin/audit`：分页审计事件。
    pub fn handle_admin_audit(&self, request: &HttpRequest) -> HttpResponse {
        let limit = Self::decoded_query(request, "limit")
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        let offset = Self::decoded_query(request, "offset")
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0);
        let Ok(events) = self.store.list_audit_events(limit, offset) else {
            return error_response(500, "internal", "failed to list audit events");
        };
        let items: Vec<serde_json::Value> = events.iter().map(audit_event_json).collect();
        json_response(200, &serde_json::json!({ "events": items }))
    }

    /// `GET /admin/audit/stats`：最近 `days` 天（默认 14、上限 90）的每日事件计数。
    pub fn handle_admin_audit_stats(&self, request: &HttpRequest) -> HttpResponse {
        let days = Self::decoded_query(request, "days")
            .and_then(|raw| raw.parse::<i64>().ok())
            .filter(|days| *days > 0 && *days <= 90)
            .unwrap_or(14) as usize;
        let now_ms = self.store.now_ms();
        let today_start = now_ms.div_euclid(DAY_MS) * DAY_MS;
        let from_day_start = today_start - DAY_MS * (days as i64 - 1);
        let Ok(rows) = self.store.audit_event_counts_since(from_day_start, 20_000) else {
            return error_response(500, "internal", "failed to aggregate audit events");
        };
        let buckets = bucket_audit_days(&rows, from_day_start, days);
        let days_json: Vec<serde_json::Value> = buckets
            .iter()
            .map(|bucket| {
                serde_json::json!({
                    "day_start": bucket.day_start,
                    "total": bucket.total,
                    "negative": bucket.negative,
                })
            })
            .collect();
        json_response(200, &serde_json::json!({ "days": days_json }))
    }

    /// `PATCH /admin/users/:id`：启用/禁用用户；禁用时吊销其全部设备连接。
    pub fn handle_admin_patch_user(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        target_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let Some(disabled) = body.get("disabled").and_then(serde_json::Value::as_bool) else {
            return error_response(400, "invalid_request", "disabled bool required");
        };
        match self.store.set_user_disabled(target_id, disabled) {
            Ok(()) => {}
            Err(StoreError::NotFound) => return error_response(404, "not_found", "user not found"),
            Err(_) => return error_response(500, "internal", "failed to update user"),
        }
        if disabled
            && let Some(callback) = &self.on_device_revoked
            && let Ok(devices) = self.store.list_devices_by_user(target_id)
        {
            for device in devices {
                callback(&device.id);
            }
        }
        self.audit(
            &auth.user.id,
            "",
            "admin_user_patched",
            &format!("{target_id}:disabled={disabled}"),
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }
}
