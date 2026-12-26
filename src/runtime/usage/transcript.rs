//! 各驱动的上下文快照。
use super::*;
/// 一次转录快照。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TranscriptSnapshot {
    /// 模型 id（可能带思考级别后缀）。
    pub model: String,
    /// 思考级别。
    pub thinking: String,
    /// 上下文占用（没读到用量时为 `None`）。
    pub usage: Option<ContextUsage>,
}

impl TranscriptSnapshot {
    pub(crate) fn opencode((provider, model, usage): (String, String, ContextUsage)) -> Self {
        let id = if provider.is_empty() || model.is_empty() {
            model
        } else {
            format!("{provider}/{model}")
        };
        Self {
            model: id,
            usage: Some(usage),
            ..Default::default()
        }
    }

    pub(crate) fn matches_model(&self, tool: &str, model: &str) -> bool {
        if model.is_empty() || self.model.is_empty() || model == self.model {
            return true;
        }
        match tool {
            "antigravity" => {
                !self.thinking.is_empty() && model == format!("{}-{}", self.model, self.thinking)
            }
            "opencode" => false,
            _ => true,
        }
    }
}

/// 按工具读取转录快照；不支持的工具有空快照。
pub fn read_transcript_snapshot(tool: &str, path: &Path) -> TranscriptSnapshot {
    match crate::runtime::local_thinking::canonical_tool(tool).as_str() {
        "antigravity" => read_antigravity_transcript_snapshot_from_path(path),
        "codex" => read_codex_transcript_snapshot_from_path(path),
        "claude" => read_claude_transcript_snapshot_from_path(path),
        _ => TranscriptSnapshot::default(),
    }
}

/// Antigravity 会话 id 对应的转录路径（拒绝路径穿越）。
pub fn antigravity_transcript_path(home: &Path, conversation_id: &str) -> Option<PathBuf> {
    let id = conversation_id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        return None;
    }
    Some(
        home.join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
    )
}

/// 读 Antigravity 转录快照。
pub fn read_antigravity_transcript_snapshot(
    home: &Path,
    conversation_id: &str,
) -> TranscriptSnapshot {
    match antigravity_transcript_path(home, conversation_id) {
        Some(path) => read_antigravity_transcript_snapshot_from_path(&path),
        None => TranscriptSnapshot::default(),
    }
}

/// 读 Antigravity 转录尾部：取最后一个 `PLANNER_RESPONSE` 的用量。
pub fn read_antigravity_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let snapshot = antigravity_snapshot(&raw);
    if snapshot.usage.is_some() || (raw.len() as u64) < TRANSCRIPT_TAIL_BYTES {
        return snapshot;
    }
    read_file_tail(path, 8 * TRANSCRIPT_TAIL_BYTES)
        .map_or(snapshot, |bytes| antigravity_snapshot(&bytes))
}

fn antigravity_snapshot(raw: &[u8]) -> TranscriptSnapshot {
    let text = String::from_utf8_lossy(raw);
    let mut latest_raw_model = String::new();
    let mut usage: Option<ContextUsage> = None;
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"PLANNER_RESPONSE\"") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if text_of(record.get("type")) != "PLANNER_RESPONSE" {
            continue;
        }
        let model = text_of(record.get("model"));
        if !model.is_empty() && !latest_raw_model.is_empty() && model != latest_raw_model {
            break;
        }
        if latest_raw_model.is_empty() && !model.is_empty() {
            latest_raw_model = model.clone();
        }
        let input_tokens = record
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = record
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read_tokens = record
            .get("cache_read_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = input_tokens.saturating_add(cache_read_tokens);
        if used > 0 {
            let model_ref = choose_non_empty(&model, &latest_raw_model);
            let max_window = infer_antigravity_context_window(&model_ref);
            usage = Some(ContextUsage {
                used_tokens: used,
                max_tokens: max_window,
                percent: compute_context_percent(used, max_window),
                input_tokens,
                output_tokens,
                cache_read_tokens,
                ..Default::default()
            });
            break;
        }
    }
    let (model, thinking) = split_antigravity_model_and_thinking(&latest_raw_model);
    TranscriptSnapshot {
        model,
        thinking,
        usage,
    }
}

/// 读 Codex 转录尾部：`turn_context` 给模型/思考级别，`token_count` 给用量。
pub fn read_codex_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let snapshot = codex_snapshot(&raw);
    if snapshot.usage.is_some() || (raw.len() as u64) < TRANSCRIPT_TAIL_BYTES {
        return snapshot;
    }
    // 大段工具输出有时覆盖尾部，恢复只追加一次有界读取。
    read_file_tail(path, 8 * TRANSCRIPT_TAIL_BYTES).map_or(snapshot, |bytes| codex_snapshot(&bytes))
}

fn codex_snapshot(raw: &[u8]) -> TranscriptSnapshot {
    let text = String::from_utf8_lossy(raw);
    let mut snapshot = TranscriptSnapshot::default();
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if snapshot.model.is_empty()
            && line.contains("\"turn_context\"")
            && let Ok(value) = serde_json::from_str::<Value>(line)
            && text_of(value.get("type")) == "turn_context"
            && let Some(payload) = value.get("payload")
        {
            snapshot.model = text_of(payload.get("model"));
            if snapshot.thinking.is_empty() {
                snapshot.thinking = text_of(payload.get("effort"));
            }
        }
        if snapshot.usage.is_none()
            && line.contains("\"token_count\"")
            && let Ok(value) = serde_json::from_str::<Value>(line)
            && text_of(value.get("type")) == "event_msg"
            && text_of(value.get("payload").and_then(|payload| payload.get("type")))
                == "token_count"
            && let Some(info) = value
                .get("payload")
                .and_then(|payload| payload.get("info"))
                .filter(|value| !value.is_null())
            && let Some(usage) = info
                .get("last_token_usage")
                .filter(|value| !value.is_null())
        {
            let input_tokens = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output_tokens = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read_tokens = usage
                .get("cached_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mut used = usage
                .get("total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if used == 0 {
                used = input_tokens;
            }
            if used > 0 {
                let max_window = info
                    .get("model_context_window")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                snapshot.usage = Some(ContextUsage {
                    used_tokens: used,
                    max_tokens: max_window,
                    percent: compute_context_percent(used, max_window),
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    ..Default::default()
                });
            }
        }
        if !snapshot.model.is_empty() && snapshot.usage.is_some() {
            break;
        }
    }
    snapshot
}

/// 读 Claude 转录尾部：最后一个 assistant 的 `message.usage`。
pub fn read_claude_transcript_snapshot_from_path(path: &Path) -> TranscriptSnapshot {
    let Some(raw) = read_file_tail(path, TRANSCRIPT_TAIL_BYTES) else {
        return TranscriptSnapshot::default();
    };
    let text = String::from_utf8_lossy(&raw);
    let mut snapshot = TranscriptSnapshot::default();
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if text_of(row.get("type")) != "assistant" {
            continue;
        }
        let Some(message) = row.get("message") else {
            continue;
        };
        let model = text_of(message.get("model"));
        if model.is_empty() || model == "<synthetic>" {
            continue;
        }
        if snapshot.model.is_empty() {
            snapshot.model = model.clone();
        }
        let Some(usage) = message.get("usage").filter(|value| !value.is_null()) else {
            continue;
        };
        let input_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_read_tokens = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write_tokens = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used = input_tokens
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens);
        if used > 0 {
            let max_window = infer_claude_context_window(&model);
            snapshot.usage = Some(ContextUsage {
                used_tokens: used,
                max_tokens: max_window,
                percent: compute_context_percent(used, max_window),
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                ..Default::default()
            });
            break;
        }
    }
    snapshot
}
