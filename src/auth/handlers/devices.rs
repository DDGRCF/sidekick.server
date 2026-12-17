//! 设备注册、配对、吊销、推送与设备码授权。
use super::{
    AuthContext, AuthServer, Device, HttpRequest, HttpResponse, Notification, Sender, StoreError,
    client_ip, error_response, generate_opaque_token, issue_access_token, json_body, json_response,
    random_code, uuid_v4,
};
use crate::push;

impl AuthServer {
    /// 鉴权并加载用户（令牌无效、设备吊销、用户禁用都返回 `None`）。
    pub fn authenticate_user(&self, request: &HttpRequest) -> Option<AuthContext> {
        let (user_id, device_id) = self.authenticate(&request.headers)?;
        if !device_id.is_empty() {
            match self.store.get_device(&device_id) {
                Ok(device) if device.revoked_at.is_none() => {}
                _ => return None,
            }
        }
        let user = self.store.get_user_by_id(&user_id).ok()?;
        if user.disabled_at.is_some() {
            return None;
        }
        Some(AuthContext { user, device_id })
    }

    pub(super) fn audit(
        &self,
        user_id: &str,
        device_id: &str,
        event: &str,
        detail: &str,
        ip: &str,
    ) {
        let _ = self
            .store
            .add_audit_event(user_id, device_id, event, detail, ip);
    }

    /// `/devices` 与 `/devices/pair`：登记设备并签发绑定该设备的令牌对。
    pub fn handle_create_device(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let kind = body
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let name = body
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let pubkey = body
            .get("pubkey")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if (kind != "phone" && kind != "bridge") || name.is_empty() || pubkey.is_empty() {
            return error_response(
                400,
                "invalid_request",
                "kind (phone|bridge), name, and pubkey required",
            );
        }
        let now = self.store.now_ms();
        let device_id = uuid_v4();
        let created = self.store.create_device(Device {
            id: device_id.clone(),
            user_id: auth.user.id.clone(),
            kind: kind.to_owned(),
            name: name.to_owned(),
            pubkey: pubkey.to_owned(),
            enroll_state: "approved".to_owned(),
            push_endpoint: String::new(),
            push_kind: String::new(),
            created_at: now,
            last_seen_at: now,
            revoked_at: None,
        });
        let Ok(device) = created else {
            return error_response(500, "internal", "failed to create device");
        };
        self.audit(
            &auth.user.id,
            &device.id,
            "device_registered",
            &format!("{kind}:{name}"),
            &client_ip(request),
        );
        let Ok((access, exp_ms)) = issue_access_token(
            &self.signing,
            &auth.user.id,
            &device.id,
            self.access_ttl_secs(),
            now / 1000,
        ) else {
            return error_response(500, "internal", "failed to issue device token");
        };
        let Ok((raw_refresh, hash_refresh)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate refresh token");
        };
        if self
            .store
            .create_refresh_token(
                &uuid_v4(),
                &auth.user.id,
                &uuid_v4(),
                &hash_refresh,
                &device.id,
                now + self.refresh_ttl_ms(),
            )
            .is_err()
        {
            return error_response(500, "internal", "failed to store refresh token");
        }
        json_response(
            200,
            &serde_json::json!({
                "device_id": device.id,
                "device": device_json(&device),
                "access_token": access,
                "refresh_token": raw_refresh,
                "expires_at_ms": exp_ms,
            }),
        )
    }

    /// `/devices`（GET）：列出用户的设备并附在线标记。
    pub fn handle_list_devices(&self, auth: Option<&AuthContext>) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let Ok(devices) = self.store.list_devices_by_user(&auth.user.id) else {
            return error_response(500, "internal", "failed to list devices");
        };
        let items: Vec<serde_json::Value> = devices
            .iter()
            .map(|device| {
                let online = self
                    .is_device_online
                    .as_ref()
                    .map(|probe| probe(&device.id))
                    .unwrap_or(false);
                let mut value = device_json(device);
                if let Some(object) = value.as_object_mut() {
                    object.insert("online".to_owned(), serde_json::Value::Bool(online));
                }
                value
            })
            .collect();
        json_response(200, &serde_json::json!({ "devices": items }))
    }

    /// `/devices/enroll`：bridge 创建配对请求（6 位数字短码 + 轮询令牌）。
    pub fn handle_enroll_create(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        if auth.device_id.is_empty() {
            return error_response(403, "device_required", "must register bridge device first");
        }
        let bridge = self.store.get_device(&auth.device_id);
        let Ok(bridge) = bridge else {
            return error_response(
                403,
                "bridge_device_required",
                "valid bridge device credential required",
            );
        };
        if bridge.kind != "bridge" || bridge.revoked_at.is_some() {
            return error_response(
                403,
                "bridge_device_required",
                "valid bridge device credential required",
            );
        }
        let Ok(user_code) = random_code(6, "0123456789") else {
            return error_response(500, "internal", "failed to generate user_code");
        };
        let Ok((poll_token, _)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate poll_token");
        };
        let enroll_id = uuid_v4();
        let expires_at = self.store.now_ms() + 5 * 60 * 1000;
        if self
            .store
            .create_enrollment(crate::store::Enrollment {
                id: enroll_id.clone(),
                bridge_device_id: bridge.id.clone(),
                user_code: user_code.clone(),
                poll_token: poll_token.clone(),
                user_id: auth.user.id.clone(),
                phone_device_id: String::new(),
                phone_pubkey: String::new(),
                approved_at: None,
                expires_at,
            })
            .is_err()
        {
            return error_response(500, "internal", "failed to create enrollment");
        }
        self.audit(
            &auth.user.id,
            &bridge.id,
            "enroll_created",
            &enroll_id,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "enroll_id": enroll_id,
                "user_code": user_code,
                "poll_token": poll_token,
                "expires_at": expires_at,
            }),
        )
    }

    /// `/devices/enroll/poll`：bridge 轮询配对状态。
    pub fn handle_enroll_poll(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let token = request
            .query_params()
            .into_iter()
            .find(|(key, _)| key == "token")
            .map(|(_, value)| value)
            .unwrap_or_default();
        if token.is_empty() {
            return error_response(400, "invalid_request", "token required");
        }
        let Ok(enrollment) = self.store.get_enrollment_by_poll_token(&token) else {
            return error_response(404, "not_found", "enrollment not found");
        };
        if enrollment.bridge_device_id != auth.device_id {
            return error_response(403, "forbidden", "enrollment belongs to another device");
        }
        if enrollment.approved_at.is_some() {
            return json_response(
                200,
                &serde_json::json!({
                    "status": "approved",
                    "user_id": enrollment.user_id,
                    "phone_device_id": enrollment.phone_device_id,
                    "phone_pubkey": enrollment.phone_pubkey,
                }),
            );
        }
        if self.store.now_ms() > enrollment.expires_at {
            return json_response(200, &serde_json::json!({ "status": "expired" }));
        }
        json_response(200, &serde_json::json!({ "status": "pending" }))
    }

    /// `/devices/enroll/approve`：手机批准配对。
    pub fn handle_enroll_approve(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        if !self.allow(&format!("enroll:{}", auth.user.id)) {
            return error_response(429, "rate_limited", "too many attempts");
        }
        let body = json_body(request);
        let text_field = |name: &str| {
            body.get(name)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let mut enroll_id = text_field("enroll_id");
        if enroll_id.is_empty() {
            enroll_id = text_field("eid");
        }
        let user_code = text_field("user_code");
        if enroll_id.is_empty() && user_code.is_empty() {
            return error_response(400, "invalid_request", "enroll_id or user_code required");
        }
        let mut phone_id = text_field("device_id");
        if phone_id.is_empty() {
            phone_id = auth.device_id.clone();
        }
        if phone_id.is_empty() {
            return error_response(400, "device_required", "phone device_id required");
        }
        let phone = self.store.get_device(&phone_id);
        let Ok(phone) = phone else {
            return error_response(403, "invalid_phone_device", "valid phone device required");
        };
        if phone.user_id != auth.user.id || phone.kind != "phone" || phone.revoked_at.is_some() {
            return error_response(403, "invalid_phone_device", "valid phone device required");
        }
        let approved =
            self.store
                .approve_enrollment(&enroll_id, user_code.trim(), &auth.user.id, &phone);
        let enrollment = match approved {
            Ok(enrollment) => enrollment,
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "enrollment not found");
            }
            Err(StoreError::Expired) => {
                return error_response(410, "expired", "enrollment expired");
            }
            Err(StoreError::Used) => {
                return error_response(409, "already_used", "enrollment already approved");
            }
            Err(_) => return error_response(500, "internal", "failed to approve enrollment"),
        };
        let bridge = self.store.get_device(&enrollment.bridge_device_id).ok();
        self.audit(
            &auth.user.id,
            &phone.id,
            "enroll_approved",
            &enrollment.bridge_device_id,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "ok": true,
                "enroll_id": enrollment.id,
                "bridge_device_id": enrollment.bridge_device_id,
                "bridge_name": bridge.as_ref().map(|device| device.name.clone()).unwrap_or_default(),
                "bridge_pubkey": bridge.as_ref().map(|device| device.pubkey.clone()).unwrap_or_default(),
            }),
        )
    }

    /// `DELETE /devices/:id`：吊销设备。
    pub fn handle_revoke_device(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        match self.store.revoke_device(&auth.user.id, device_id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to revoke device"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_revoked",
            "",
            &client_ip(request),
        );
        if let Some(callback) = &self.on_device_revoked {
            callback(device_id);
        }
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `PUT /devices/:id/push`：设置离线推送端点。
    pub fn handle_set_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        if !body.is_object() {
            return error_response(400, "invalid_request", "invalid json body");
        }
        let endpoint = body
            .get("endpoint")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let kind_raw = body
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let endpoint = match push::validate_endpoint(endpoint, self.push_allow_private) {
            Ok(endpoint) => endpoint,
            Err(error) => return error_response(400, "invalid_push_endpoint", &error),
        };
        let kind = match push::normalize_kind(kind_raw) {
            Ok(kind) => kind,
            Err(error) => return error_response(400, "invalid_push_kind", &error),
        };
        match self
            .store
            .set_device_push(&auth.user.id, device_id, &endpoint.url, &kind)
        {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "phone device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to save push endpoint"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_push_updated",
            &kind,
            &client_ip(request),
        );
        json_response(
            200,
            &serde_json::json!({
                "ok": true,
                "push_endpoint": endpoint.url,
                "push_kind": kind,
            }),
        )
    }

    /// `DELETE /devices/:id/push`：清除离线推送端点。
    pub fn handle_clear_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        match self.store.clear_device_push(&auth.user.id, device_id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "device not found");
            }
            Err(_) => return error_response(500, "internal", "failed to clear push endpoint"),
        }
        self.audit(
            &auth.user.id,
            device_id,
            "device_push_cleared",
            "",
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `POST /devices/:id/push/test`：向该手机发送一条测试推送。
    pub fn handle_test_device_push(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
        device_id: &str,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let device = match self.store.get_device(device_id) {
            Ok(device)
                if device.revoked_at.is_none()
                    && device.user_id == auth.user.id
                    && device.kind == "phone" =>
            {
                device
            }
            _ => return error_response(404, "not_found", "phone device not found"),
        };
        if device.push_endpoint.trim().is_empty() {
            return error_response(
                400,
                "push_not_configured",
                "push endpoint is not configured for this device",
            );
        }
        let sender = Sender::new();
        let sender = if self.push_allow_private {
            sender.with_allow_private()
        } else {
            sender
        };
        let notification = Notification {
            version: 1,
            kind: "test".to_owned(),
            timestamp: self.store.now_ms(),
            ..Default::default()
        };
        let request_built = sender.build_request(
            &device.id,
            &device.push_endpoint,
            &device.push_kind,
            &notification,
            self.store.now_ms(),
        );
        let push_request = match request_built {
            Ok(Some(request)) => request,
            Ok(None) => return json_response(200, &serde_json::json!({ "ok": true })),
            Err(error) => return error_response(502, "push_delivery_failed", &error),
        };
        let delivered = match &self.push_transport {
            Some(transport) => {
                push::deliver(&|http_request| transport(http_request), &push_request)
            }
            None => {
                let transport = crate::net::outbound::CurlTransport::default();
                push::deliver(
                    &|http_request| {
                        crate::net::outbound::HttpTransport::request(&transport, http_request)
                    },
                    &push_request,
                )
            }
        };
        match delivered {
            Ok(()) => {
                let _ = request;
                json_response(200, &serde_json::json!({ "ok": true }))
            }
            Err(error) => error_response(502, "push_delivery_failed", &error),
        }
    }

    /// `GET /auth/device/approve`：返回内嵌批准页（`Cache-Control: no-store`）。
    pub fn handle_device_approve_page() -> HttpResponse {
        let html = include_str!("../device_approve.html");
        HttpResponse {
            status: 200,
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                ),
                ("Cache-Control".to_owned(), "no-store".to_owned()),
            ],
            body: html.as_bytes().to_vec(),
        }
    }

    /// `POST /auth/device/approve`：用户批准设备码。
    pub fn handle_device_approve(
        &self,
        request: &HttpRequest,
        auth: Option<&AuthContext>,
    ) -> HttpResponse {
        let Some(auth) = auth else {
            return error_response(401, "unauthorized", "authorization required");
        };
        let body = json_body(request);
        let user_code = body
            .get("user_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if user_code.is_empty() {
            return error_response(400, "invalid_request", "user_code required");
        }
        let normalized = user_code.trim().to_uppercase();
        match self.store.approve_device_code(&normalized, &auth.user.id) {
            Ok(()) => {}
            Err(StoreError::NotFound) => {
                return error_response(404, "not_found", "user_code not found");
            }
            Err(StoreError::Expired) => return error_response(410, "expired", "user_code expired"),
            Err(StoreError::Used) => {
                return error_response(409, "already_used", "user_code already approved");
            }
            Err(_) => return error_response(500, "internal", "failed to approve device_code"),
        }
        self.audit(
            &auth.user.id,
            "",
            "device_code_approved",
            user_code,
            &client_ip(request),
        );
        json_response(200, &serde_json::json!({ "ok": true }))
    }

    /// `POST /auth/device/token`：设备轮询换取令牌。
    pub fn handle_device_token(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let device_code = body
            .get("device_code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if device_code.is_empty() {
            return error_response(400, "invalid_request", "device_code required");
        }
        let record = match self.store.consume_approved_device_code(device_code) {
            Ok(record) => record,
            Err(StoreError::Expired) => {
                return error_response(410, "expired", "device_code expired");
            }
            Err(_) => return error_response(404, "not_found", "device_code not found"),
        };
        if record.approved_at.is_none() || record.user_id.is_empty() {
            return json_response(202, &serde_json::json!({ "status": "pending" }));
        }
        match self.store.get_user_by_id(&record.user_id) {
            Ok(user) if user.disabled_at.is_none() => {}
            _ => return error_response(403, "account_disabled", "account is disabled"),
        }
        self.issue_token_pair(&record.user_id, "")
    }
}

/// 设备记录的 JSON 形状（与基线 `store.Device` 标签一致）。
pub fn device_json(device: &Device) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert(
        "id".to_owned(),
        serde_json::Value::String(device.id.clone()),
    );
    if !device.user_id.is_empty() {
        object.insert(
            "user_id".to_owned(),
            serde_json::Value::String(device.user_id.clone()),
        );
    }
    object.insert(
        "kind".to_owned(),
        serde_json::Value::String(device.kind.clone()),
    );
    object.insert(
        "name".to_owned(),
        serde_json::Value::String(device.name.clone()),
    );
    object.insert(
        "pubkey".to_owned(),
        serde_json::Value::String(device.pubkey.clone()),
    );
    object.insert(
        "enroll_state".to_owned(),
        serde_json::Value::String(device.enroll_state.clone()),
    );
    if !device.push_endpoint.is_empty() {
        object.insert(
            "push_endpoint".to_owned(),
            serde_json::Value::String(device.push_endpoint.clone()),
        );
    }
    if !device.push_kind.is_empty() {
        object.insert(
            "push_kind".to_owned(),
            serde_json::Value::String(device.push_kind.clone()),
        );
    }
    object.insert(
        "created_at".to_owned(),
        serde_json::Value::from(device.created_at),
    );
    object.insert(
        "last_seen_at".to_owned(),
        serde_json::Value::from(device.last_seen_at),
    );
    if let Some(revoked_at) = device.revoked_at {
        object.insert("revoked_at".to_owned(), serde_json::Value::from(revoked_at));
    }
    serde_json::Value::Object(object)
}
