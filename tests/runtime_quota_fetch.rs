//! 额度抓取：OpenCode / Devin / Claude / Grok 的解析与传输桩，全程不联网。
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::runtime::http::{
    CurlTransport, HttpRequest, HttpResponse, HttpTransport, clamp_percent, round_to_percent,
};
use sidekick_core::runtime::timefmt::{format_month_day, parse_rfc3339, parse_unix_seconds};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn home(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-quota-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn write(root: &Path, rel: &str, body: &str) -> TResult {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

/// 记录请求并按固定响应回复的传输层。
struct StubTransport {
    status: u16,
    body: Vec<u8>,
    seen: std::rc::Rc<std::cell::RefCell<Vec<HttpRequest>>>,
}

impl HttpTransport for StubTransport {
    fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
        self.seen.borrow_mut().push(request.clone());
        Ok(HttpResponse {
            status: self.status,
            body: self.body.clone(),
        })
    }
}

#[test]
fn http_helpers_clamp_and_round() {
    assert_eq!(clamp_percent(-5), 0);
    assert_eq!(clamp_percent(150), 100);
    assert_eq!(clamp_percent(42), 42);
    assert_eq!(round_to_percent(41.4), 41);
    assert_eq!(round_to_percent(41.5), 42);
    assert_eq!(round_to_percent(-3.0), 0);
}

#[test]
fn curl_args_cover_method_headers_and_body() {
    let request = HttpRequest {
        method: "post".to_owned(),
        url: "https://example.test/x".to_owned(),
        headers: vec![("Accept".to_owned(), "application/json".to_owned())],
        body: Some(b"{}".to_vec()),
        timeout_secs: 0,
        max_body_bytes: 10,
    };
    let args = CurlTransport::args(&request);
    assert!(args.contains(&"POST".to_owned()));
    assert!(args.contains(&"Accept: application/json".to_owned()));
    assert!(args.contains(&"@-".to_owned()));
    // 超时最小 1 秒。
    let index = args.iter().position(|arg| arg == "--max-time");
    assert_eq!(
        index.and_then(|index| args.get(index + 1)),
        Some(&"1".to_owned())
    );
    assert_eq!(args.last(), Some(&"https://example.test/x".to_owned()));
}

#[test]
fn timefmt_parses_rfc3339_and_unix() {
    assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_rfc3339("2026-12-14T08:30:00Z"), Some(1_797_237_000));
    // 2222 年之后仍能解析（不溢出）。
    assert!(parse_rfc3339("2222-01-01T00:00:00Z").unwrap_or(0) > 0);
    assert_eq!(
        parse_rfc3339("2026-12-14T08:30:00.123Z"),
        Some(1_797_237_000)
    );
    // +08:00 偏移要减掉。
    assert_eq!(
        parse_rfc3339("2026-12-14T16:30:00+08:00"),
        Some(1_797_237_000)
    );
    assert_eq!(parse_rfc3339("2026-13-14T08:30:00Z"), None);
    assert_eq!(parse_rfc3339("not a time"), None);
    assert_eq!(parse_rfc3339("2026-12-14 08:30:00"), Some(1_797_237_000));

    assert_eq!(parse_unix_seconds("1797227400"), Some(1_797_227_400));
    assert_eq!(parse_unix_seconds("1797227400.9"), Some(1_797_227_400));
    assert_eq!(parse_unix_seconds("null"), None);
    assert_eq!(format_month_day(0), "01-01");
    assert_eq!(format_month_day(1_797_237_000), "12-14");
}

#[test]
fn opencode_reads_go_key_and_sorts_windows() -> TResult {
    let root = home("opencode")?;
    let data = root.join("opencode");
    std::fs::create_dir_all(&data)?;
    write(&data, "auth.json", r#"{"opencode-go":{"key":" go-key "}}"#)?;
    assert_eq!(
        sidekick_core::runtime::quota_opencode::read_go_key(&data),
        Some("go-key".to_owned())
    );
    // Zen-only 凭据没有 key。
    write(&data, "auth.json", r#"{"opencode-zen":{"key":"zen"}}"#)?;
    assert_eq!(
        sidekick_core::runtime::quota_opencode::read_go_key(&data),
        None
    );
    write(&data, "auth.json", r#"{"opencode-go":{"key":"go-key"}}"#)?;

    let payload = r#"{"usage":{
        "rolling":{"status":"ok","percent":3,"resetsAt":"2026-12-14T12:00:00Z"},
        "weekly":{"status":"ok","percent":11.2,"resetsAt":"2026-12-20T12:00:00Z"},
        "monthly":{"status":"limit","percent":99.6,"resetsAt":"2027-01-01T00:00:00Z"}
    }}"#;
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let transport = StubTransport {
        status: 200,
        body: payload.as_bytes().to_vec(),
        seen: seen.clone(),
    };
    let info = sidekick_core::runtime::quota_opencode::fetch_quota(&transport, &data, 7)
        .ok_or("应解析出额度")?;
    assert_eq!(info.updated_unix_ms, 7);
    assert_eq!(info.plan, "");
    // 消耗最大的排最前。
    assert_eq!(info.windows.len(), 3);
    assert_eq!(info.windows[0].label, "30d");
    assert_eq!(info.windows[0].used_percent, 100);
    assert_eq!(info.windows[1].label, "7d");
    assert_eq!(info.windows[2].label, "5h");

    let request = seen.borrow().first().cloned().ok_or("应发出请求")?;
    assert_eq!(request.method, "GET");
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(name, _)| name == "Authorization")
            .map(|(_, value)| value.clone()),
        Some("Bearer go-key".to_owned())
    );

    // 403 与空负载都不报额度。
    let denied = StubTransport {
        status: 403,
        body: payload.as_bytes().to_vec(),
        seen: Default::default(),
    };
    assert!(sidekick_core::runtime::quota_opencode::fetch_quota(&denied, &data, 0).is_none());
    assert!(sidekick_core::runtime::quota_opencode::parse_usage_json(b"{}", 0).is_none());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn devin_parses_plan_status_and_hides_windows() -> TResult {
    let root = home("devin")?;
    write(
        &root,
        ".local/share/devin/credentials.toml",
        "windsurf_api_key = \"key-1\"\napi_server_url = \"https://example.test/\"\n",
    )?;
    let credentials =
        sidekick_core::runtime::quota_devin::read_credentials(&root).ok_or("应读到凭据")?;
    assert_eq!(credentials.api_key, "key-1");
    assert_eq!(credentials.api_server_url, "https://example.test");
    let body = sidekick_core::runtime::quota_devin::request_body("key-1");
    let parsed: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        parsed.pointer("/metadata/apiKey").and_then(|v| v.as_str()),
        Some("key-1")
    );
    assert_eq!(
        parsed.pointer("/metadata/ideName").and_then(|v| v.as_str()),
        Some("windsurf")
    );

    let payload = r#"{"userStatus":{"planStatus":{
        "dailyQuotaRemainingPercent":25,
        "weeklyQuotaRemainingPercent":80.4,
        "dailyQuotaResetAtUnix":"1797227400",
        "weeklyQuotaResetAtUnix":1797814800,
        "overageBalanceMicros":"1250000",
        "planInfo":{"planName":"Teams","teamsTier":"tier-2","hideWeeklyQuota":false}
    }}}"#;
    let info = sidekick_core::runtime::quota_devin::parse_user_status_json(payload.as_bytes(), 9)
        .ok_or("应解析出额度")?;
    assert_eq!(info.plan, "Teams");
    assert_eq!(info.windows.len(), 2);
    assert_eq!(info.windows[0].label, "7d");
    assert_eq!(info.windows[0].used_percent, 20);
    assert_eq!(info.windows[0].resets_at_unix_sec, 1_797_814_800);
    assert_eq!(info.windows[1].label, "1d");
    assert_eq!(info.windows[1].used_percent, 75);
    assert_eq!(info.windows[1].resets_at_unix_sec, 1_797_227_400);
    assert_eq!(info.summary, "溢出余额 1.25");

    // hideWeeklyQuota 隐藏窗口；teamsTier 兜底套餐名。
    let hidden = r#"{"userStatus":{"planStatus":{
        "weeklyQuotaRemainingPercent":90,
        "planInfo":{"teamsTier":"tier-9","hideWeeklyQuota":true}
    }}}"#;
    let info = sidekick_core::runtime::quota_devin::parse_user_status_json(hidden.as_bytes(), 0)
        .ok_or("应解析出额度")?;
    assert_eq!(info.plan, "tier-9");
    assert!(info.windows.is_empty());
    assert!(sidekick_core::runtime::quota_devin::parse_user_status_json(b"{}", 0).is_none());
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn devin_fetch_posts_connect_request() -> TResult {
    let root = home("devin-post")?;
    write(
        &root,
        ".local/share/devin/credentials.toml",
        "windsurf_api_key = \"key-1\"\n",
    )?;
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let transport = StubTransport {
        status: 200,
        body: br#"{"userStatus":{"planStatus":{"dailyQuotaRemainingPercent":100,"planInfo":{"planName":"Pro"}}}}"#.to_vec(),
        seen: seen.clone(),
    };
    let info = sidekick_core::runtime::quota_devin::fetch_quota(&transport, &root, 3)
        .ok_or("应抓到额度")?;
    assert_eq!(info.plan, "Pro");
    let request = seen.borrow().first().cloned().ok_or("应发出请求")?;
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.url,
        "https://server.codeium.com/exa.seat_management_pb.SeatManagementService/GetUserStatus"
    );
    assert!(
        request
            .headers
            .iter()
            .any(|(name, value)| name == "Connect-Protocol-Version" && value == "1")
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_parses_both_usage_shapes() -> TResult {
    let object_shape =
        br#"{"plan":"max","five_hour":{"utilization":0.42,"resets_at":"2026-12-14T12:00:00Z"},
        "seven_day_opus":{"utilization":84.4,"resets_at":1797227400},
        "unknown_window":{"utilization":50}}"#;
    let info = sidekick_core::runtime::quota_claude::parse_usage_json(object_shape, 5)
        .ok_or("应解析出额度")?;
    assert_eq!(info.plan, "max");
    assert_eq!(info.updated_unix_ms, 5);
    // 5h 在前，7d 在后，未知窗口被丢弃。
    assert_eq!(
        info.windows
            .iter()
            .map(|window| (window.label.as_str(), window.used_percent))
            .collect::<Vec<_>>(),
        vec![("5h", 42), ("7d", 84)]
    );

    let list_shape = br#"[
        {"name":"daily","used_percent":30,"resetsAt":"2026-12-15T00:00:00Z"},
        {"kind":"five_hour","used_fraction":0.5}
    ]"#;
    let info = sidekick_core::runtime::quota_claude::parse_usage_json(list_shape, 0)
        .ok_or("列表形态也应解析")?;
    assert_eq!(
        info.windows
            .iter()
            .map(|window| (window.label.as_str(), window.used_percent))
            .collect::<Vec<_>>(),
        vec![("5h", 50), ("1d", 30)]
    );

    assert!(sidekick_core::runtime::quota_claude::parse_usage_json(b"[]", 0).is_none());
    assert!(sidekick_core::runtime::quota_claude::parse_usage_json(b"\"str\"", 0).is_none());
    Ok(())
}

#[test]
fn claude_persists_rotated_tokens_with_other_fields() -> TResult {
    let root = home("claude-cred")?;
    write(
        &root,
        ".claude/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"old","refreshToken":"r1","expiresAt":1,"subscriptionType":"max"},"other":42}"#,
    )?;
    let credentials =
        sidekick_core::runtime::quota_claude::read_credentials(&root).ok_or("应读到凭据")?;
    assert_eq!(credentials.access_token, "old");
    assert_eq!(credentials.subscription_type, "max");

    let grant = sidekick_core::runtime::quota_claude::TokenGrant {
        access_token: "new".to_owned(),
        refresh_token: "r2".to_owned(),
        expires_in: 3600,
    };
    sidekick_core::runtime::quota_claude::persist_tokens(&root, &grant, 1_000)?;
    let raw = std::fs::read_to_string(root.join(".claude/.credentials.json"))?;
    let parsed: serde_json::Value = serde_json::from_str(&raw)?;
    assert_eq!(
        parsed
            .pointer("/claudeAiOauth/accessToken")
            .and_then(|v| v.as_str()),
        Some("new")
    );
    assert_eq!(
        parsed
            .pointer("/claudeAiOauth/refreshToken")
            .and_then(|v| v.as_str()),
        Some("r2")
    );
    // 保留其它字段与过期时间。
    assert_eq!(parsed.pointer("/other").and_then(|v| v.as_i64()), Some(42));
    assert_eq!(
        parsed
            .pointer("/claudeAiOauth/expiresAt")
            .and_then(|v| v.as_i64()),
        Some(1_000 + 3_600_000)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(root.join(".claude/.credentials.json"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn claude_fetch_refreshes_expired_and_unauthorized_tokens() -> TResult {
    let root = home("claude-fetch")?;
    write(
        &root,
        ".claude/.credentials.json",
        r#"{"claudeAiOauth":{"accessToken":"expired","refreshToken":"r1","expiresAt":10}}"#,
    )?;
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    // 传输层：刷新接口返回新令牌，用量接口返回 payload。
    struct TwoPhase {
        seen: std::rc::Rc<std::cell::RefCell<Vec<HttpRequest>>>,
    }
    impl HttpTransport for TwoPhase {
        fn request(&self, request: &HttpRequest) -> Result<HttpResponse, String> {
            self.seen.borrow_mut().push(request.clone());
            if request.url.ends_with("/v1/oauth/token") {
                return Ok(HttpResponse {
                    status: 200,
                    body: br#"{"access_token":"fresh","refresh_token":"r2","expires_in":3600}"#
                        .to_vec(),
                });
            }
            Ok(HttpResponse {
                status: 200,
                body: br#"{"five_hour":{"utilization":10}}"#.to_vec(),
            })
        }
    }
    let transport = TwoPhase { seen: seen.clone() };
    let info = sidekick_core::runtime::quota_claude::fetch_quota(&transport, &root, 100_000)
        .ok_or("应抓到额度")?;
    assert_eq!(info.windows.len(), 1);
    assert_eq!(info.windows[0].label, "5h");
    // 先刷新、再读用量，且用量用的是新令牌。
    let requests = seen.borrow().clone();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.ends_with("/v1/oauth/token"));
    assert!(
        requests[1]
            .headers
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer fresh")
    );
    // 令牌已写回。
    let raw = std::fs::read_to_string(root.join(".claude/.credentials.json"))?;
    assert!(raw.contains("fresh"));
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn grok_billing_parses_notes_and_window() -> TResult {
    let payload = br#"{
        "subscription_tier":"SuperGrok",
        "config":{
            "currentPeriod":{"type":"weekly","start":"2026-12-08T00:00:00Z","end":"2026-12-15T00:00:00Z"},
            "onDemandCap":{"val":10},
            "onDemandUsed":{"val":2.5},
            "prepaidBalance":{"val":3}
        }
    }"#;
    let info =
        sidekick_core::runtime::quota_acp::parse_billing_json(payload, 11).ok_or("应解析出额度")?;
    assert_eq!(info.plan, "SuperGrok");
    assert_eq!(info.updated_unix_ms, 11);
    assert_eq!(info.windows.len(), 1);
    assert_eq!(info.windows[0].label, "weekly");
    assert_eq!(info.windows[0].used_percent, 25);
    assert_eq!(info.windows[0].resets_at_unix_sec, 1_797_292_800);
    assert_eq!(
        info.summary,
        "周期自 12-08 · 预付 3.00 · 随用随付 2.50/10.00"
    );

    // 没有配置时只报套餐名；全空则返回 None。
    let plan_only = br#"{"subscription_tier":"Free"}"#;
    let info = sidekick_core::runtime::quota_acp::parse_billing_json(plan_only, 0)
        .ok_or("应解析出套餐")?;
    assert_eq!(info.plan, "Free");
    assert!(info.windows.is_empty());
    assert!(sidekick_core::runtime::quota_acp::parse_billing_json(b"{}", 0).is_none());
    assert!(sidekick_core::runtime::quota_acp::parse_billing_json(b"[]", 0).is_none());
    Ok(())
}

struct StubStdio {
    result: Result<serde_json::Value, String>,
}

impl sidekick_core::runtime::quota_acp::AcpStdio for StubStdio {
    fn call(
        &self,
        binary: &Path,
        args: &[String],
        method: &str,
    ) -> Result<serde_json::Value, String> {
        assert!(binary.ends_with("grok"), "binary={binary:?}");
        assert_eq!(args, vec!["agent".to_owned(), "stdio".to_owned()]);
        assert_eq!(method, "_x.ai/billing");
        self.result.clone()
    }
}

#[test]
fn grok_fetch_requires_binary_and_parses_reply() -> TResult {
    let root = home("grok")?;
    let mut overrides = std::collections::BTreeMap::new();

    // 没有二进制：直接不报额度（也不调用 stdio）。
    let stub = StubStdio {
        result: Ok(serde_json::json!({"subscription_tier": "x"})),
    };
    assert!(sidekick_core::runtime::quota_acp::fetch_quota(&stub, &overrides, &root, 0).is_none());

    // 用覆盖表指向一个名字以 grok 结尾的假二进制。
    let fake = root.join("grok");
    write(&root, "grok", "#!/bin/sh\n")?;
    overrides.insert("grok".to_owned(), fake.to_string_lossy().to_string());
    let info = sidekick_core::runtime::quota_acp::fetch_quota(&stub, &overrides, &root, 4)
        .ok_or("应抓到额度")?;
    assert_eq!(info.plan, "x");

    let failing = StubStdio {
        result: Err("acp initialize: boom".to_owned()),
    };
    assert!(
        sidekick_core::runtime::quota_acp::fetch_quota(&failing, &overrides, &root, 0).is_none()
    );
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[test]
fn authorization_stays_out_of_get_arguments() {
    let args = CurlTransport::args(&HttpRequest {
        method: "GET".into(),
        headers: vec![("Authorization".into(), "Bearer demo".into())],
        ..Default::default()
    });
    assert!(!args.join(" ").contains("Bearer demo"));
    assert!(args.iter().any(|arg| arg == "@-"));
}

#[test]
fn opencode_reports_only_explicit_plan_and_measured_windows() {
    let info = sidekick_core::runtime::quota_opencode::parse_usage_json(
        br#"{"plan":"go","usage":{"rolling":{"percent":12},"weekly":{}}}"#,
        1,
    );
    assert!(info.is_some_and(|q| q.plan == "go" && q.windows.len() == 1));
}

#[cfg(unix)]
#[test]
fn grok_agent_alias_is_scoped_to_its_installation() -> TResult {
    use sidekick_core::runtime::quota_acp::resolve_binary;
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = home("grok-alias")?;
    let bin = root.join(".grok/bin");
    std::fs::create_dir_all(&bin)?;
    let installed = root.join(".grok/downloads/grok-test-linux");
    write(&root, ".grok/downloads/grok-test-linux", "#!/bin/sh\n")?;
    std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o700))?;
    symlink(&installed, bin.join("agent"))?;
    assert_eq!(
        resolve_binary(&Default::default(), &root)?,
        bin.join("agent")
    );
    symlink(&installed, bin.join("grok"))?;
    assert_eq!(
        resolve_binary(&Default::default(), &root)?,
        bin.join("grok")
    );
    std::fs::remove_dir_all(root)?;
    Ok(())
}
