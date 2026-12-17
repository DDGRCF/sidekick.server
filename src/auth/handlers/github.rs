//! GitHub OAuth 登录回调与跳转。
use super::{
    AuthServer, HttpRequest, HttpResponse, allowed_redirect_uri, client_ip, default_redirect_uri,
    encode_query, error_response, generate_opaque_token, github_authorize_url, is_browser_redirect,
    uuid_v4,
};

/// GitHub 用户信息（`/user` 应答里用到的字段）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GitHubUser {
    /// GitHub 数字 id。
    pub id: i64,
    /// 登录名。
    pub login: String,
    /// 展示名。
    pub name: String,
    /// 头像地址。
    pub avatar_url: String,
}

pub(super) fn redirect_response(location: &str) -> HttpResponse {
    HttpResponse {
        status: 302,
        headers: vec![("Location".to_owned(), location.to_owned())],
        body: Vec::new(),
    }
}

impl AuthServer {
    fn query_value(request: &HttpRequest, key: &str) -> String {
        request
            .query_params()
            .into_iter()
            .find(|(name, _)| crate::auth::http::query_unescape(name) == key)
            .map(|(_, value)| crate::auth::http::query_unescape(&value))
            .unwrap_or_default()
    }

    fn transport_request(
        &self,
        request: &crate::net::outbound::HttpRequest,
    ) -> Result<crate::net::outbound::HttpResponse, String> {
        match &self.http_transport {
            Some(transport) => transport(request),
            None => {
                let transport = crate::net::outbound::CurlTransport::default();
                crate::net::outbound::HttpTransport::request(&transport, request)
            }
        }
    }

    /// `GET /auth/github/start`：生成 state 并重定向到 GitHub 授权页。
    pub fn handle_github_start(&self, request: &HttpRequest) -> HttpResponse {
        let redirect_uri = Self::query_value(request, "redirect_uri");
        if !allowed_redirect_uri(&self.config.public_url, &redirect_uri) {
            return error_response(400, "invalid_redirect_uri", "redirect_uri not allowlisted");
        }
        let redirect_uri = default_redirect_uri(&self.config.public_url, &redirect_uri);
        let Ok((state, _)) = generate_opaque_token() else {
            return error_response(500, "internal", "failed to generate state");
        };
        let expires_at = self.store.now_ms() + 5 * 60 * 1000;
        if self
            .store
            .create_oauth_state(&state, &redirect_uri, expires_at)
            .is_err()
        {
            return error_response(500, "internal", "failed to persist state");
        }
        redirect_response(&github_authorize_url(
            &self.config.public_url,
            &self.github_web_url,
            &self.config.gh_client_id,
            &state,
            &redirect_uri,
        ))
    }

    /// 用授权码换取 GitHub 访问令牌，再拉取用户资料。
    ///
    /// # Errors
    /// HTTP 失败、非 200、缺少字段时返回错误描述。
    pub fn exchange_github_code(&self, code: &str) -> Result<GitHubUser, String> {
        let form = encode_query(&[
            ("client_id", &self.config.gh_client_id),
            ("client_secret", &self.config.gh_client_secret),
            ("code", code),
        ]);
        let token_url = format!(
            "{}/login/oauth/access_token",
            self.github_web_url.trim_end_matches('/')
        );
        let token_response = self.transport_request(&crate::net::outbound::HttpRequest {
            method: "POST".to_owned(),
            url: token_url,
            headers: vec![
                ("Accept".to_owned(), "application/json".to_owned()),
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
            ],
            body: Some(form.into_bytes()),
            timeout_secs: 8,
            max_body_bytes: 1 << 20,
        })?;
        if token_response.status != 200 {
            return Err(format!("github token status {}", token_response.status));
        }
        let token_body: serde_json::Value =
            serde_json::from_slice(&token_response.body).map_err(|error| error.to_string())?;
        let access_token = token_body
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if access_token.is_empty() {
            let reason = token_body
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            return Err(format!("missing access_token: {reason}"));
        }
        let user_url = format!("{}/user", self.github_api_url.trim_end_matches('/'));
        let user_response = self.transport_request(&crate::net::outbound::HttpRequest {
            method: "GET".to_owned(),
            url: user_url,
            headers: vec![
                ("Authorization".to_owned(), format!("Bearer {access_token}")),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: None,
            timeout_secs: 8,
            max_body_bytes: 1 << 20,
        })?;
        if user_response.status != 200 {
            return Err(format!("github user status {}", user_response.status));
        }
        let user_body: serde_json::Value =
            serde_json::from_slice(&user_response.body).map_err(|error| error.to_string())?;
        let id = user_body
            .get("id")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        let login = user_body
            .get("login")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        if id == 0 || login.is_empty() {
            return Err("invalid github user response".to_owned());
        }
        Ok(GitHubUser {
            id,
            login,
            name: user_body
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
            avatar_url: user_body
                .get("avatar_url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned(),
        })
    }

    /// `GET /auth/github/callback`：消费 state、换令牌、落用户并回跳或直接登录。
    pub fn handle_github_callback(&self, request: &HttpRequest) -> HttpResponse {
        let code = Self::query_value(request, "code");
        let state = Self::query_value(request, "state");
        if code.is_empty() || state.is_empty() {
            return error_response(400, "invalid_request", "missing code or state");
        }
        let Ok(redirect_uri) = self.store.consume_oauth_state(&state) else {
            return error_response(400, "invalid_state", "oauth state invalid or expired");
        };
        let Ok(gh_user) = self.exchange_github_code(&code) else {
            return error_response(502, "oauth_failed", "github oauth exchange failed");
        };
        if !self.config.gh_allowed_logins.is_empty()
            && !self
                .config
                .gh_allowed_logins
                .iter()
                .any(|login| login == &gh_user.login)
        {
            self.audit("", "", "login_denied", &gh_user.login, &client_ip(request));
            return error_response(403, "login_denied", "github user not allowlisted");
        }
        let Ok(user) = self.store.upsert_github_user(
            &uuid_v4(),
            gh_user.id,
            &gh_user.login,
            &gh_user.name,
            &gh_user.avatar_url,
        ) else {
            return error_response(500, "internal", "failed to upsert user");
        };
        if user.disabled_at.is_some() {
            return error_response(403, "account_disabled", "account is disabled");
        }
        if redirect_uri.starts_with("sidekick://")
            || is_browser_redirect(&self.config.public_url, &redirect_uri)
        {
            let Ok((app_code, _)) = generate_opaque_token() else {
                return error_response(500, "internal", "failed to generate auth code");
            };
            let expires_at = self.store.now_ms() + 2 * 60 * 1000;
            if self
                .store
                .create_auth_code(&app_code, &user.id, expires_at)
                .is_err()
            {
                return error_response(500, "internal", "failed to save auth code");
            }
            self.audit(
                &user.id,
                "",
                "login_oauth",
                &user.login,
                &client_ip(request),
            );
            let target = append_query_param(&redirect_uri, "code", &app_code);
            return redirect_response(&target);
        }
        self.audit(
            &user.id,
            "",
            "login_oauth",
            &user.login,
            &client_ip(request),
        );
        self.respond_login_result(&user, "")
    }
}

/// 在 URL 上设置查询参数（保留其它参数并按 key 字典序重排，与 Go `url.Values.Encode` 相同）。
pub fn append_query_param(uri: &str, key: &str, value: &str) -> String {
    let (base, query) = match uri.split_once('?') {
        Some((base, query)) => (base, query),
        None => (uri, ""),
    };
    let mut params: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, raw)) => (name.to_owned(), raw.to_owned()),
            None => (pair.to_owned(), String::new()),
        })
        .collect();
    params.retain(|(name, _)| name != key);
    params.push((key.to_owned(), value.to_owned()));
    let refs: Vec<(&str, &str)> = params
        .iter()
        .map(|(name, raw)| (name.as_str(), raw.as_str()))
        .collect();
    format!("{base}?{}", encode_query(&refs))
}
