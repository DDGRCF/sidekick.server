//! 双重认证、恢复码和防重放。
use super::{
    AuthServer, HttpRequest, HttpResponse, StoreError, User, client_ip, error_response,
    generate_opaque_token, generate_recovery_codes, generate_totp_secret, hash_recovery_code,
    issue_access_token, json_body, json_response, otpauth_uri, uuid_v4, verify_recovery_code,
    verify_totp_code,
};

impl AuthServer {
    /// 由 Bearer 令牌或 MFA 工单解析用户；返回 `(用户, 是否来自工单)`。
    ///
    /// # Errors
    /// 无凭证、令牌/工单无效、设备吊销或账号禁用时返回错误文案。
    pub fn resolve_user_from_auth_or_ticket(
        &self,
        request: &HttpRequest,
        mfa_ticket: &str,
    ) -> Result<(User, bool), String> {
        let header = request.header("authorization").unwrap_or("");
        if header.starts_with("Bearer ") {
            let Some((user_id, device_id)) = self.authenticate(&request.headers) else {
                return Err("invalid bearer token".to_owned());
            };
            if !device_id.is_empty() {
                match self.store.get_device(&device_id) {
                    Ok(device) if device.revoked_at.is_none() => {}
                    _ => return Err("device revoked".to_owned()),
                }
            }
            let user = self
                .store
                .get_user_by_id(&user_id)
                .map_err(|error| error.to_string())?;
            if user.disabled_at.is_some() {
                return Err("account disabled".to_owned());
            }
            return Ok((user, false));
        }
        if !mfa_ticket.is_empty() {
            let user_id = self
                .store
                .get_mfa_ticket(mfa_ticket)
                .map_err(|error| error.to_string())?;
            let user = self
                .store
                .get_user_by_id(&user_id)
                .map_err(|error| error.to_string())?;
            if user.disabled_at.is_some() {
                return Err("account disabled".to_owned());
            }
            return Ok((user, true));
        }
        Err("authorization or mfa_ticket required".to_owned())
    }

    fn verify_totp_no_replay(&self, user_id: &str, secret: &str, code: &str) -> bool {
        let now_secs = u64::try_from(self.store.now_ms() / 1000).unwrap_or(0);
        match self.totp_replay.lock() {
            Ok(mut guard) => verify_totp_code(&mut guard, user_id, secret, code, now_secs),
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                verify_totp_code(&mut guard, user_id, secret, code, now_secs)
            }
        }
    }

    /// `/auth/totp/enroll`：生成并保存待确认的 TOTP 密钥。
    pub fn handle_totp_enroll(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let user = match self.resolve_user_from_auth_or_ticket(request, ticket) {
            Ok((user, _)) => user,
            Err(error) => return error_response(401, "unauthorized", &error),
        };
        if user.totp_enabled {
            return error_response(409, "totp_already_enabled", "totp already enabled");
        }
        let Ok(secret) = generate_totp_secret() else {
            return error_response(500, "internal", "failed to generate totp secret");
        };
        match self.store.set_user_totp_secret(&user.id, &secret) {
            Ok(()) => {}
            Err(StoreError::Used) => {
                return error_response(409, "totp_already_enabled", "totp already enabled");
            }
            Err(_) => return error_response(500, "internal", "failed to save totp secret"),
        }
        json_response(
            200,
            &serde_json::json!({
                "secret": secret,
                "otpauth_uri": otpauth_uri(&user.login, &secret),
            }),
        )
    }

    /// `/auth/totp/confirm`：确认 TOTP 码并生成恢复码；来自工单时同时下发令牌对。
    pub fn handle_totp_confirm(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if code.is_empty() {
            return error_response(400, "invalid_request", "code required");
        }
        let (user, via_ticket) = match self.resolve_user_from_auth_or_ticket(request, ticket) {
            Ok(result) => result,
            Err(error) => return error_response(401, "unauthorized", &error),
        };
        if user.totp_secret.is_empty() {
            return error_response(400, "totp_not_enrolled", "call /auth/totp/enroll first");
        }
        if !self.verify_totp_no_replay(&user.id, &user.totp_secret, code.trim()) {
            return error_response(401, "invalid_totp", "invalid totp code");
        }
        let Ok(codes) = generate_recovery_codes() else {
            return error_response(500, "internal", "failed to generate recovery codes");
        };
        let mut hashes = Vec::with_capacity(codes.len());
        for code in &codes {
            match hash_recovery_code(code) {
                Ok(hash) => hashes.push(hash),
                Err(_) => {
                    return error_response(500, "internal", "failed to hash recovery code");
                }
            }
        }
        if self.store.enable_user_totp(&user.id, &hashes).is_err() {
            return error_response(500, "internal", "failed to enable totp");
        }
        self.audit(
            &user.id,
            "",
            "totp_enabled",
            &user.login,
            &client_ip(request),
        );
        if via_ticket {
            if self.store.consume_mfa_ticket(ticket).is_err() {
                return error_response(401, "invalid_ticket", "mfa ticket invalid");
            }
            let now = self.store.now_ms();
            let Ok((access, exp_ms)) = issue_access_token(
                &self.signing,
                &user.id,
                "",
                self.access_ttl_secs(),
                now / 1000,
            ) else {
                return error_response(500, "internal", "failed to issue access token");
            };
            let Ok((raw_refresh, hash_refresh)) = generate_opaque_token() else {
                return error_response(500, "internal", "failed to generate refresh token");
            };
            if self
                .store
                .create_refresh_token(
                    &uuid_v4(),
                    &user.id,
                    &uuid_v4(),
                    &hash_refresh,
                    "",
                    now + self.refresh_ttl_ms(),
                )
                .is_err()
            {
                return error_response(500, "internal", "failed to persist refresh token");
            }
            return json_response(
                200,
                &serde_json::json!({
                    "recovery_codes": codes,
                    "access_token": access,
                    "refresh_token": raw_refresh,
                    "expires_at_ms": exp_ms,
                    "user_id": user.id,
                }),
            );
        }
        json_response(200, &serde_json::json!({ "recovery_codes": codes }))
    }

    /// `/auth/totp/verify`：用工单 + TOTP/恢复码换取令牌对。
    pub fn handle_totp_verify(&self, request: &HttpRequest) -> HttpResponse {
        let body = json_body(request);
        let ticket = body
            .get("mfa_ticket")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if ticket.is_empty() || code.is_empty() {
            return error_response(400, "invalid_request", "mfa_ticket and code required");
        }
        if !self.allow(&format!("totp:{ticket}")) {
            return error_response(429, "rate_limited", "too many attempts");
        }
        let Ok(user_id) = self.store.get_mfa_ticket(ticket) else {
            return error_response(401, "invalid_ticket", "mfa ticket invalid or expired");
        };
        let user = match self.store.get_user_by_id(&user_id) {
            Ok(user) if user.disabled_at.is_none() => user,
            _ => return error_response(403, "account_disabled", "user unavailable"),
        };
        if !user.totp_enabled {
            return error_response(
                428,
                "totp_enroll_required",
                "must enroll and confirm totp first",
            );
        }
        let trimmed = code.trim();
        let mut valid = self.verify_totp_no_replay(&user.id, &user.totp_secret, trimmed);
        if !valid && let Ok(hashes) = self.store.list_unused_recovery_hashes(&user.id) {
            for hash in hashes {
                if verify_recovery_code(trimmed, &hash)
                    && self.store.mark_recovery_code_used(&user.id, &hash).is_ok()
                {
                    valid = true;
                    self.audit(&user.id, "", "recovery_code_used", "", &client_ip(request));
                    break;
                }
            }
        }
        if !valid {
            self.audit(&user.id, "", "totp_failed", "", &client_ip(request));
            return error_response(401, "invalid_totp", "invalid totp or recovery code");
        }
        if self.store.consume_mfa_ticket(ticket).is_err() {
            return error_response(401, "invalid_ticket", "mfa ticket already used");
        }
        self.audit(&user.id, "", "totp_verified", "", &client_ip(request));
        self.issue_token_pair(&user.id, "")
    }
}
