//! Pi 的 OAuth 额度适配。只读取当前供应商，登录、令牌刷新与写回由 Pi 负责。
use super::{
    http::{HttpRequest, HttpTransport, round_to_percent},
    quota_claude,
    timefmt::parse_rfc3339,
    usage,
};
use crate::frames::{QuotaInfo, QuotaWindow};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Read;

type Parser = fn(&[u8], i64) -> Option<QuotaInfo>;

/// 仅固定的供应商编号可以向对应服务发请求。自定义地址和 API key 不参与。
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Provider {
    Codex,
    Claude,
    Gemini,
    Copilot,
}

impl Provider {
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "openai-codex" => Self::Codex,
            "anthropic" => Self::Claude,
            "google-gemini-cli" => Self::Gemini,
            "github-copilot" => Self::Copilot,
            _ => return None,
        })
    }
    pub(crate) fn login(self, id: &str, now: i64) -> Option<Login> {
        let dir = std::env::var_os("PI_CODING_AGENT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| super::quota_providers::default_home().join(".pi/agent"));
        let path = dir.join("auth.json");
        if !path.is_absolute() || !path.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .ok()?
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .ok()?;
        let auth: Value = serde_json::from_slice(&bytes).ok()?;
        self.credentials(auth.get(id)?, now)
    }
    fn credentials(self, entry: &Value, now: i64) -> Option<Login> {
        if entry["type"] != "oauth"
            || entry["expires"].as_i64()? <= now
            || entry["enterpriseUrl"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        {
            return None;
        }
        let field = |key: &str| {
            entry[key]
                .as_str()
                .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        };
        // Pi 保存的 Copilot access 只供推理；GitHub API 使用原始 GitHub OAuth token。
        let token = field(if self == Self::Copilot {
            "refresh"
        } else {
            "access"
        })?;
        let mut req = HttpRequest {
            method: "GET".into(),
            headers: vec![("Authorization".into(), format!("Bearer {token}"))],
            timeout_secs: 6,
            max_body_bytes: 1024 * 1024,
            ..Default::default()
        };
        let parse: Parser = match self {
            Self::Codex => {
                req.url = "https://chatgpt.com/backend-api/wham/usage".into();
                req.headers
                    .push(("ChatGPT-Account-Id".into(), field("accountId")?.into()));
                codex
            }
            Self::Claude => {
                req = quota_claude::usage_request(token);
                quota_claude::parse_usage_json
            }
            Self::Gemini => {
                req.url = "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota".into();
                req.method = "POST".into();
                req.headers
                    .push(("Content-Type".into(), "application/json".into()));
                req.body = Some(
                    json!({"project":field("projectId")?})
                        .to_string()
                        .into_bytes(),
                );
                gemini
            }
            Self::Copilot => {
                req.url = "https://api.github.com/copilot_internal/user".into();
                req.headers
                    .push(("User-Agent".into(), "Sidekick-Bridge".into()));
                copilot
            }
        };
        Some(Login {
            identity: Sha256::digest(entry.to_string().as_bytes()).into(),
            req,
            parse,
        })
    }
}

/// 凭据仅存在于工作线程，缓存只保留不可逆指纹和结构化额度。
pub(crate) struct Login {
    pub(crate) identity: [u8; 32],
    req: HttpRequest,
    parse: Parser,
}

impl Login {
    pub(crate) fn fetch(&self, http: &dyn HttpTransport, now: i64) -> Option<QuotaInfo> {
        let res = http.request(&self.req).ok()?;
        if res.status != 200 {
            return None;
        }
        (self.parse)(&res.body, now)
    }
}

fn codex(raw: &[u8], now: i64) -> Option<QuotaInfo> {
    let data: Value = serde_json::from_slice(raw).ok()?;
    let window = |key: &str| {
        let w = &data["rate_limit"][key];
        json!({
            "used_percent": w["used_percent"],
            "resets_at": w["reset_at"],
            "window_minutes": w["limit_window_seconds"].as_u64().map(|s|s/60)
        })
    };
    usage::codex_quota(
        &json!({
            "primary":window("primary_window"),
            "secondary":window("secondary_window"),
            "plan_type":data["plan_type"],
            "credits":data["credits"]
        }),
        now,
    )
}

fn reset(date: &Value) -> i64 {
    let Some(date) = date.as_str().filter(|s| s.is_ascii()) else {
        return 0;
    };
    if date.len() == 10 {
        parse_rfc3339(&format!("{date}T00:00:00Z")).unwrap_or_default()
    } else {
        parse_rfc3339(date).unwrap_or_default()
    }
}

fn gemini(raw: &[u8], now: i64) -> Option<QuotaInfo> {
    let data: Value = serde_json::from_slice(raw).ok()?;
    let windows: Vec<_> = data["buckets"]
        .as_array()?
        .iter()
        .filter_map(|b| {
            Some(QuotaWindow {
                label: b["modelId"].as_str()?.into(),
                used_percent: round_to_percent(100. * (1. - b["remainingFraction"].as_f64()?)),
                resets_at_unix_sec: reset(&b["resetTime"]),
                ..Default::default()
            })
        })
        .take(64)
        .collect();
    (!windows.is_empty()).then_some(QuotaInfo {
        windows,
        updated_unix_ms: now,
        ..Default::default()
    })
}

fn copilot(raw: &[u8], now: i64) -> Option<QuotaInfo> {
    let data: Value = serde_json::from_slice(raw).ok()?;
    let premium = &data["quota_snapshots"]["premium_interactions"];
    if premium["unlimited"] == true {
        return None;
    }
    let remaining = premium["percent_remaining"].as_f64().or_else(|| {
        let cap = premium["entitlement"].as_f64().filter(|v| *v > 0.)?;
        Some(100. * premium["remaining"].as_f64()? / cap)
    })?;
    Some(QuotaInfo {
        plan: data["copilot_plan"].as_str().unwrap_or_default().into(),
        updated_unix_ms: now,
        windows: vec![QuotaWindow {
            label: "Premium".into(),
            used_percent: round_to_percent(100. - remaining),
            resets_at_unix_sec: reset(&data["quota_reset_date"]),
            ..Default::default()
        }],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::http::{CurlTransport, HttpResponse};

    struct Fixture(Value);
    impl HttpTransport for Fixture {
        fn request(&self, req: &HttpRequest) -> Result<HttpResponse, String> {
            assert!(req.url.starts_with("https://"));
            assert!(
                !CurlTransport::args(req)
                    .join(" ")
                    .contains("fixture-secret")
            );
            Ok(HttpResponse {
                status: 200,
                body: self.0.to_string().into_bytes(),
            })
        }
    }

    #[test]
    fn exact_oauth_routes_return_real_windows() -> Result<(), &'static str> {
        let entry = json!({"type":"oauth","access":"fixture-secret","refresh":"fixture-secret-gh","expires":10000,"accountId":"fixture","projectId":"test"});
        let cases = [
            (
                "openai-codex",
                json!({"rate_limit":{"primary_window":{"used_percent":20,"reset_at":3600,"limit_window_seconds":18000}}}),
            ),
            (
                "anthropic",
                json!({"five_hour":{"utilization":20,"resets_at":"1970-01-01T01:00:00Z"}}),
            ),
            (
                "google-gemini-cli",
                json!({"buckets":[{"modelId":"flash","remainingFraction":0.8,"resetTime":"1970-01-01T01:00:00Z"}]}),
            ),
            (
                "github-copilot",
                json!({"quota_snapshots":{"premium_interactions":{"remaining":8,"entitlement":10}},"quota_reset_date":"1970-01-01T01:00:00Z"}),
            ),
        ];
        for (id, response) in cases {
            let p = Provider::from_id(id).ok_or("missing adapter")?;
            let auth = p.credentials(&entry, 1).ok_or("invalid login")?;
            let quota = auth.fetch(&Fixture(response), 1).ok_or("missing report")?;
            let w = quota.windows.first().ok_or("missing window")?;
            assert_eq!(w.used_percent, 20, "{id}");
            assert_eq!(w.resets_at_unix_sec, 3600, "{id}");
            assert!(p.credentials(&entry, 10000).is_none());
        }
        Ok(())
    }
    #[test]
    fn unknown_and_api_key_logins_are_not_queried() -> Result<(), &'static str> {
        assert!(Provider::from_id("custom-openai-codex").is_none());
        let p = Provider::Codex;
        let mut entry = json!({"type":"api_key","access":"fake","accountId":"one","expires":1000});
        assert!(p.credentials(&entry, 0).is_none());
        entry["type"] = json!("oauth");
        let first = p.credentials(&entry, 0).ok_or("first")?;
        entry["accountId"] = json!("two");
        let next = p.credentials(&entry, 0).ok_or("second")?;
        assert_ne!(first.identity, next.identity);
        entry["accountId"] = Value::Null;
        assert!(p.credentials(&entry, 0).is_none());
        Ok(())
    }
}
