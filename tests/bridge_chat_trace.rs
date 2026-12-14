//! 串线诊断：标识截断、seq 提取、统计窗口与日志级别策略。
#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};

use sidekick_core::bridge::chat_trace::{
    ChatTrace, RpcTraceWindow, chat_trace_verbose, seq_of, short_id,
};
use sidekick_core::frames::{Message, Part, Role, TextPart, ToolCallPart};
use sidekick_core::logging::{LogFormat, LogValue, Logger};

/// 可共享的日志写入器。
#[derive(Clone, Default)]
struct Capture(Arc<Mutex<String>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.0.lock().map_err(|_| std::io::Error::other("lock"))?;
        guard.push_str(&String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn trace(level: sidekick_core::logging::Level) -> (ChatTrace, Capture) {
    let capture = Capture::default();
    let logger = Logger::new(level, LogFormat::Text, capture.clone());
    (ChatTrace::with_verbose(logger, false), capture)
}

#[test]
fn short_id_trims_to_twelve_characters() {
    assert_eq!(short_id("abc"), "abc");
    assert_eq!(short_id("123456789012"), "123456789012");
    assert_eq!(short_id("1234567890123456"), "123456789012");
    // 多字节字符不会切坏。
    assert_eq!(short_id("会话标识符一二三四五六七八九十"), "会话标识");
}

#[test]
fn seq_extremes() {
    let messages = vec![
        Message {
            seq: 5,
            ..Default::default()
        },
        Message {
            seq: 2,
            ..Default::default()
        },
        Message {
            seq: 9,
            ..Default::default()
        },
    ];
    assert_eq!(seq_of(&messages, true), 2);
    assert_eq!(seq_of(&messages, false), 9);
    assert_eq!(seq_of(&[], false), 0);
}

#[test]
fn verbose_flag_reads_env() {
    // 只验证解析函数不会 panic；环境变量的具体值由测试机决定。
    let _ = chat_trace_verbose();
}

#[test]
fn window_counts_and_flushes_once() {
    let (trace_handle, capture) = trace(sidekick_core::logging::Level::Info);
    let mut window = RpcTraceWindow::default();
    window.observe(&Message {
        seq: 3,
        role: Role::User,
        parts: vec![Part::Text(TextPart {
            text: "问题".to_owned(),
        })],
        ..Default::default()
    });
    window.observe(&Message {
        seq: 7,
        role: Role::Assistant,
        parts: vec![
            Part::Text(TextPart {
                text: "回答".to_owned(),
            }),
            Part::ToolCall(ToolCallPart {
                call_id: "c1".to_owned(),
                name: "read".to_owned(),
                ..Default::default()
            }),
        ],
        ..Default::default()
    });
    window.count_draft();
    window.flush(
        &trace_handle,
        "peer-123456789012",
        "sid-abcdefghijkl",
        "replay",
    );
    assert_eq!(window, RpcTraceWindow::default(), "flush 后应清零");

    let output = capture
        .0
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    assert!(output.contains("[chat] rpc.window"), "输出：{output}");
    assert!(output.contains("peer-1234567"), "输出：{output}");
    assert!(output.contains("reason=replay"), "输出：{output}");
    assert!(output.contains("maxSeq=7"), "输出：{output}");
    assert!(output.contains("userFrames=1"), "输出：{output}");
    assert!(output.contains("textParts=1"), "输出：{output}");
    assert!(output.contains("toolFrames=1"), "输出：{output}");
    assert!(output.contains("drafts=1"), "输出：{output}");

    // 空窗口不落日志。
    let before = capture.0.lock().map(|guard| guard.len()).unwrap_or(0);
    RpcTraceWindow::default().flush(&trace_handle, "peer", "sid", "empty");
    assert_eq!(
        capture.0.lock().map(|guard| guard.len()).unwrap_or(0),
        before
    );
}

#[test]
fn debug_level_follows_verbose_flag() {
    let capture = Capture::default();
    let logger = Logger::new(
        sidekick_core::logging::Level::Info,
        LogFormat::Text,
        capture.clone(),
    );
    let quiet = ChatTrace::with_verbose(logger, false);
    quiet.debug("draft", &[("sid", LogValue::Str("s"))]);
    assert!(
        capture
            .0
            .lock()
            .map(|guard| guard.is_empty())
            .unwrap_or(false),
        "非 verbose 的 debug 应被 Info 阈值过滤"
    );

    let capture = Capture::default();
    let logger = Logger::new(
        sidekick_core::logging::Level::Info,
        LogFormat::Text,
        capture.clone(),
    );
    let loud = ChatTrace::with_verbose(logger, true);
    loud.debug("draft", &[("sid", LogValue::Str("s"))]);
    assert!(
        capture
            .0
            .lock()
            .map(|guard| guard.contains("[chat] draft"))
            .unwrap_or(false),
        "verbose 时应以 Info 输出"
    );
}
