//! 结构化日志级别、文本/JSON 输出与查询脱敏的对照测试（P1.3）。
//!
//! 对照 Go 基线 `internal/logging/logging_test.go`。日志器显式持有写入器，
//! 无进程全局状态；时间由注入时钟固定。
#![forbid(unsafe_code)]

use sidekick_core::logging::{Level, LogValue, parse_level, redact_query, setup, setup_with_clock};

const FIXED_MS: i64 = 1_796_137_200_000; // 2026-12-01T15:00:00Z

fn fixed_now() -> i64 {
    FIXED_MS
}

#[test]
fn parse_level_matches_go() -> Result<(), Box<dyn std::error::Error>> {
    for (input, want) in [
        ("debug", Level::Debug),
        ("DEBUG", Level::Debug),
        (" Debug ", Level::Debug),
        (" warn ", Level::Warn),
        ("warning", Level::Warn),
        ("error", Level::Error),
        ("info", Level::Info),
        ("bogus", Level::Info),
        ("", Level::Info),
    ] {
        assert_eq!(parse_level(input), want, "ParseLevel({input:?})");
    }
    Ok(())
}

#[test]
fn json_setup_filters_levels_and_includes_source_at_debug() -> Result<(), Box<dyn std::error::Error>>
{
    let shared = SharedBuffer::default();
    let logger = setup_with_clock("debug", "json", shared.clone_writer(), fixed_now);
    logger.info(
        "http",
        &[
            ("method", LogValue::Str("GET")),
            ("status", LogValue::I64(200)),
        ],
    )?;
    let out = shared.take_string();
    let rec: serde_json::Value = serde_json::from_str(out.trim())?;
    assert_eq!(rec["msg"], "http");
    assert_eq!(rec["level"], "INFO");
    assert_eq!(rec["time"], "2026-12-01T15:00:00Z");
    assert_eq!(rec["method"], "GET");
    assert_eq!(rec["status"], 200);
    assert!(
        rec.get("source").is_some(),
        "debug 级别配置下记录应携带 source"
    );
    assert!(
        rec["source"]["file"]
            .as_str()
            .is_some_and(|f| f.ends_with("logging.rs"))
    );

    let filtered = setup("info", "JSON", shared.clone_writer());
    filtered.debug("dropped", &[])?;
    assert_eq!(shared.take_string(), "", "info 级别下 debug 记录不应泄漏");

    let upper = setup(" INFO ", "json", shared.clone_writer());
    upper.info("kept", &[])?;
    let out = shared.take_string();
    assert!(
        out.contains("\"msg\":\"kept\""),
        "格式大小写不敏感应识别 JSON：{out}"
    );
    Ok(())
}

#[test]
fn text_setup_format() -> Result<(), Box<dyn std::error::Error>> {
    let shared = SharedBuffer::default();
    let logger = setup_with_clock("warn", "text", shared.clone_writer(), fixed_now);
    logger.warn("dev login used", &[("ip", LogValue::Str("127.0.0.1"))])?;
    logger.info("below threshold", &[])?;
    let out = shared.take_string();
    assert!(out.starts_with("time="), "文本记录应以 time= 开头：{out}");
    assert!(out.contains("level=WARN"), "应含 WARN 级别：{out}");
    assert!(out.contains("dev login used"), "应含消息：{out}");
    assert!(out.contains("ip=127.0.0.1"), "应含结构化字段：{out}");
    assert!(!out.contains("below threshold"), "低于阈值的记录不应输出");
    assert_eq!(out.lines().count(), 1);
    Ok(())
}

#[test]
fn redact_query_matches_go() -> Result<(), Box<dyn std::error::Error>> {
    for (path, query, want) in [
        (
            "/auth/github/callback",
            "code=secret&state=x",
            "/auth/github/callback",
        ),
        (
            "/devices/enroll/poll",
            "token=secret",
            "/devices/enroll/poll",
        ),
        ("/devices/enroll", "token=secret", "/devices/enroll"),
        ("/admin/ui/users/", "x=1", "/admin/ui/users/"),
        ("/devices", "kind=phone", "/devices?kind=phone"),
        ("/admin/audit", "limit=50", "/admin/audit?limit=50"),
        ("/auth", "next=/home", "/auth?next=/home"),
        ("/devices", "", "/devices"),
        ("/auth/callback", "", "/auth/callback"),
    ] {
        assert_eq!(
            redact_query(path, query),
            want,
            "RedactQuery({path:?}, {query:?})"
        );
    }
    Ok(())
}

/// 测试用共享写入器：不依赖全局状态即可读回 Logger 输出。
#[derive(Clone, Default)]
struct SharedBuffer {
    inner: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl SharedBuffer {
    fn clone_writer(&self) -> SharedWriter {
        SharedWriter {
            inner: self.inner.clone(),
        }
    }

    fn take_string(&self) -> String {
        // 中毒时取回内部值继续读出测试输出，不使用 expect。
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let taken = std::mem::take(&mut *guard);
        String::from_utf8_lossy(&taken).into_owned()
    }
}

/// 共享写入器的写端。
struct SharedWriter {
    inner: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl std::io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn sensitive_attributes_are_removed_in_both_formats() -> Result<(), Box<dyn std::error::Error>> {
    for format in ["text", "json"] {
        let shared = SharedBuffer::default();
        let logger = setup_with_clock("info", format, shared.clone_writer(), fixed_now);
        logger.info(
            "http",
            &[
                ("Authorization", "secret-marker".into()),
                ("body", "body-marker".into()),
                ("status", 200_i64.into()),
            ],
        )?;
        let out = shared.take_string();
        assert!(!out.contains("marker"));
        assert!(out.contains("200"));
    }
    assert_eq!(
        redact_query("/devices", "kind=phone&access_token=marker"),
        "/devices"
    );
    Ok(())
}
