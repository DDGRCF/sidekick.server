//! 离线推送：端点 SSRF 防线、类型归一化、冷却与请求组装。
#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use sidekick_core::push::{
    KIND_NTFY, KIND_UNIFIEDPUSH, Notification, Sender, format_ntfy, is_blocked_ip,
    normalize_event_kind, normalize_kind, validate_endpoint,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn note(kind: &str) -> Notification {
    Notification {
        version: 1,
        kind: kind.to_owned(),
        bridge_id: "b1".to_owned(),
        bridge_name: String::new(),
        sid: "s1".to_owned(),
        tool: String::new(),
        timestamp: 0,
    }
}

#[test]
fn normalizes_kinds() {
    assert_eq!(normalize_kind("").as_deref(), Ok(KIND_UNIFIEDPUSH));
    assert_eq!(normalize_kind("  NTFY ").as_deref(), Ok(KIND_NTFY));
    assert_eq!(
        normalize_kind("unifiedpush").as_deref(),
        Ok(KIND_UNIFIEDPUSH)
    );
    assert!(normalize_kind("apns").is_err());

    for kind in ["approval", "question", "turn_completed", "error", "test"] {
        assert_eq!(
            normalize_event_kind(&format!(" {kind} ")).as_deref(),
            Some(kind)
        );
    }
    assert_eq!(
        normalize_event_kind("Turn_Completed").as_deref(),
        Some("turn_completed")
    );
    assert!(normalize_event_kind("other").is_none());
    assert!(normalize_event_kind("").is_none());
}

#[test]
fn validates_endpoints_against_ssrf() -> TResult {
    // 正常 https。
    let endpoint = validate_endpoint("https://push.example.com/topic", false);
    let Ok(endpoint) = endpoint else {
        return Err("应通过".into());
    };
    assert_eq!(endpoint.url, "https://push.example.com/topic");
    assert_eq!(endpoint.host, "push.example.com");
    // 空、过长、非 https、带凭据、缺主机。
    assert!(validate_endpoint("", false).is_err());
    let long = format!("https://example.com/{}", "a".repeat(2100));
    assert!(validate_endpoint(&long, false).is_err());
    assert!(validate_endpoint("http://example.com/x", false).is_err());
    assert!(validate_endpoint("https://user:pass@example.com/x", false).is_err());
    assert!(validate_endpoint("https:///path", false).is_err());
    assert!(validate_endpoint("ftp://example.com", false).is_err());
    // localhost 与 .local。
    assert!(validate_endpoint("https://localhost:8443/x", false).is_err());
    assert!(validate_endpoint("https://printer.local/x", false).is_err());
    // 私网/回环/链路本地 IP。
    for host in [
        "127.0.0.1",
        "10.0.0.5",
        "192.168.1.2",
        "169.254.1.1",
        "[::1]",
        "[fd00::1]",
    ] {
        let url = format!("https://{host}/x");
        assert!(validate_endpoint(&url, false).is_err(), "{host} 应被拒");
    }
    // 允许内网时 http 与私网放行，但凭据仍拒绝。
    let allowed = validate_endpoint("http://127.0.0.1:9000/topic", true);
    let Ok(allowed) = allowed else {
        return Err("测试模式应允许内网".into());
    };
    assert_eq!(allowed.url, "http://127.0.0.1:9000/topic");
    assert!(validate_endpoint("http://u:p@127.0.0.1/x", true).is_err());
    // 查询串与端口保留。
    let with_port = validate_endpoint("https://push.example.com:8443/t?x=1", false);
    let Ok(with_port) = with_port else {
        return Err("应通过".into());
    };
    assert_eq!(with_port.url, "https://push.example.com:8443/t");
    Ok(())
}

#[test]
fn blocked_ip_ranges() {
    for blocked in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3)),
        IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(169, 254, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
    ] {
        assert!(is_blocked_ip(&blocked), "{blocked} 应被禁");
    }
    for allowed in [
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
        IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111)),
    ] {
        assert!(!is_blocked_ip(&allowed), "{allowed} 应放行");
    }
}

#[test]
fn cooldown_rules() -> TResult {
    let sender = Sender::new().with_allow_private();
    let start = Instant::now();
    assert!(sender.allow_at("d1", &note("turn_completed"), start));
    assert!(!sender.allow_at(
        "d1",
        &note("turn_completed"),
        start + Duration::from_secs(5)
    ));
    assert!(sender.allow_at(
        "d1",
        &note("turn_completed"),
        start + Duration::from_secs(15)
    ));
    // 不同类型独立计时。
    assert!(sender.allow_at("d1", &note("error"), start));
    // 不同设备独立。
    assert!(sender.allow_at("d2", &note("turn_completed"), start));
    // 审批/提问降到 3 秒。
    assert!(sender.allow_at("d1", &note("approval"), start));
    assert!(!sender.allow_at("d1", &note("approval"), start + Duration::from_secs(2)));
    assert!(sender.allow_at("d1", &note("approval"), start + Duration::from_secs(3)));
    // test 永不限流。
    assert!(sender.allow_at("d1", &note("test"), start));
    assert!(sender.allow_at("d1", &note("test"), start));
    // 自定义冷却。
    let custom = Sender::new().with_cooldown(Duration::from_secs(60));
    assert!(custom.allow_at("d1", &note("turn_completed"), start));
    assert!(!custom.allow_at(
        "d1",
        &note("turn_completed"),
        start + Duration::from_secs(30)
    ));
    Ok(())
}

#[test]
fn builds_unifiedpush_and_ntfy_requests() -> TResult {
    let sender = Sender::new();
    let request = sender
        .build_request(
            "d1",
            "https://push.example.com/topic",
            "unifiedpush",
            &note("turn_completed"),
            1_700_000_000_000,
        )
        .map_err(|e| e.to_string())?
        .ok_or("应生成请求")?;
    assert_eq!(request.method, "POST");
    assert_eq!(request.url, "https://push.example.com/topic");
    assert_eq!(
        request.headers,
        vec![
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "sidekick-relay/1".to_owned()),
        ]
    );
    let body: serde_json::Value = serde_json::from_slice(&request.body)?;
    assert_eq!(body["v"], 1);
    assert_eq!(body["kind"], "turn_completed");
    assert_eq!(body["bridge_id"], "b1");
    assert_eq!(body["sid"], "s1");
    assert_eq!(body["ts"], 1_700_000_000_000i64);
    // 空字段省略。
    assert!(body.get("tool").is_none());
    assert!(body.get("bridge_name").is_none());

    // ntfy：正文仍是 JSON，额外加标题/优先级/标签头。
    let ntfy = sender
        .build_request(
            "d1",
            "https://ntfy.example.com/topic",
            "ntfy",
            &note("approval"),
            1_700_000_000_001,
        )
        .map_err(|e| e.to_string())?
        .ok_or("应生成请求")?;
    let headers: Vec<(String, String)> = ntfy.headers.clone();
    assert_eq!(headers[0].1, "text/plain; charset=utf-8");
    assert_eq!(
        headers[2],
        (
            "Title".to_owned(),
            "Agent · Waiting for approval".to_owned()
        )
    );
    assert_eq!(headers[3], ("Priority".to_owned(), "4".to_owned()));
    assert_eq!(headers[4], ("Tags".to_owned(), "warning".to_owned()));
    let body: serde_json::Value = serde_json::from_slice(&ntfy.body)?;
    assert_eq!(body["kind"], "approval");

    // 冷却期内返回 None；非法端点报错。
    let second = sender
        .build_request(
            "d1",
            "https://ntfy.example.com/topic",
            "ntfy",
            &note("approval"),
            1_700_000_000_002,
        )
        .map_err(|e| e.to_string())?;
    assert!(second.is_none());
    assert!(
        sender
            .build_request("d1", "http://10.0.0.1/x", "ntfy", &note("error"), 1)
            .is_err()
    );
    Ok(())
}

#[test]
fn ntfy_copy_matches_baseline() {
    let mut n = note("turn_completed");
    assert_eq!(
        format_ntfy(&n),
        (
            "Agent · Turn completed".to_owned(),
            "3".to_owned(),
            "sparkles".to_owned()
        )
    );
    n.tool = "codex".to_owned();
    n.bridge_name = "studio".to_owned();
    assert_eq!(format_ntfy(&n).0, "studio · codex · Turn completed");
    n.kind = "question".to_owned();
    assert_eq!(
        format_ntfy(&n),
        (
            "studio · codex · Waiting for input".to_owned(),
            "4".to_owned(),
            "question".to_owned()
        )
    );
    n.kind = "error".to_owned();
    assert_eq!(format_ntfy(&n).2, "x");
    n.kind = "test".to_owned();
    assert_eq!(
        format_ntfy(&n),
        (
            "OMS · Offline push ready".to_owned(),
            "3".to_owned(),
            "white_check_mark".to_owned()
        )
    );
}
