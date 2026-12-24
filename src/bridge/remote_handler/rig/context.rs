//! Rig 工作记忆。以完整轮次和一批调用及其全部返回值作为切分单元，摘要没有控制权限。
use super::{Worker, lock, model};
mod compaction;
use compaction::{settings, split, summary_input, units};
use rig_core::message::Message;
use serde_json::{Value, json};
use std::time::Duration;

const TURN_LIMIT: usize = 32;

struct Turn {
    id: String,
    messages: Vec<Value>,
}

pub(super) struct WorkingMemory {
    turns: Vec<Turn>,
    pub(super) summary: String,
    pub(super) window: u64,
}
impl Default for WorkingMemory {
    fn default() -> Self {
        let window = std::env::var("DOCKLET_RIG_CONTEXT_TOKENS")
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| (8192..=1_048_576).contains(n))
            .unwrap_or(32768);
        Self {
            turns: vec![],
            summary: String::new(),
            window,
        }
    }
}

impl WorkingMemory {
    pub(super) fn push(&mut self, id: &str, role: &str, text: &str) {
        if !matches!(role, "user" | "assistant" | "transfer") {
            return;
        }
        if self.turns.last().is_none_or(|t| t.id != id) {
            self.turns.push(Turn {
                id: id.into(),
                messages: Vec::new(),
            });
            // 连续取消时也不能无限积压未压缩的轮次。
            if self.turns.len() > TURN_LIMIT {
                self.turns.remove(0);
            }
        }
        if let Some(turn) = self.turns.last_mut() {
            turn.messages.push(json!([role, text]));
        }
    }
    pub(super) fn current(&self) -> Vec<&Value> {
        self.turns
            .last()
            .into_iter()
            .flat_map(|t| t.messages.iter())
            .collect()
    }
    pub(super) fn dialogue(&self) -> Vec<&Value> {
        self.turns.iter().flat_map(|t| t.messages.iter()).collect()
    }
    fn plan(&self, input: &Value) -> Option<(usize, Value)> {
        let limit = settings(self.window);
        let used = units(input);
        if self.turns.len() < 2
            || (self.turns.len() < TURN_LIMIT && !limit.should_compact(used, self.window))
        {
            return None;
        }
        let groups: Vec<_> = self.turns.iter().map(|t| json!(t.messages)).collect();
        let overhead = used.saturating_sub(units(&input["dialogue"]));
        let budget = self.window.saturating_sub(limit.reserve_tokens + overhead);
        let cut = split(&groups, budget, limit);
        Some((
            cut,
            json!({"previous":self.summary,"dialogue":&groups[..cut]}),
        ))
    }
}

#[derive(Default)]
pub(super) struct Observations {
    pub(super) recent: Vec<Value>,
    summary: String,
}

// 限制独立摘要请求大小。超大观察仍保留名称、结果片段和截断标识。
fn excerpt(value: &Value, limit: usize) -> String {
    let mut raw = value.to_string();
    if raw.len() > limit {
        raw.truncate(raw.floor_char_boundary(limit));
        raw.push('…');
    }
    raw
}
// 一个模型消息的调用与回执是同一切分单元，不能只保留最后一个工具的编号。
fn preview(row: &Value, limit: usize) -> Value {
    if let Some(batch) = row.as_array() {
        let each = limit / batch.len().max(1);
        return Value::Array(batch.iter().map(|v| preview(v, each)).collect());
    }
    json!({"call_id":row["call_id"],"error":row["error"],"tool_call":{"name":row["tool_call"]["name"]},
        "result":{"truncated":true,"preview":excerpt(&row["result"],limit)}})
}
fn statuses(row: &Value) -> Value {
    if let Some(batch) = row.as_array() {
        return Value::Array(batch.iter().map(statuses).collect());
    }
    json!({"name":row["tool_call"]["name"],"error":row["error"]==true ||row["result"].get("error").is_some(),"success":row["result"]["success"]})
}

impl Worker {
    fn summarize(&self, epoch: u64, guidance: u8, window: u64, source: &Value) -> Option<String> {
        let max = (window as usize * 2).min(96 * 1024);
        // 先给上一份摘要保留空间，所有待折叠单元均分剩余预算，避免长文件挤掉后续结论。
        let rows = source["dialogue"]
            .as_array()
            .or_else(|| source["observations"].as_array())?;
        let each = max.saturating_sub(4096) / rows.len().max(1);
        let history = rows
            .iter()
            .map(|row| Message::user(excerpt(row, each)))
            .collect();
        let input = summary_input(source["previous"].as_str()?, history)?;
        model::auxiliary(
            &self.bin,
            &self.dir,
            &input,
            Duration::from_secs(20),
            || {
                let r = lock(&self.room);
                r.state.epoch != epoch || r.state.guidance != guidance
            },
        )
    }

    // 锁内只取快照和提交结果。移交、停止或新指令使摘要失效。
    pub(super) fn prepare_context(
        &self,
        epoch: u64,
        guidance: u8,
        input: &mut Value,
        obs: &mut Observations,
    ) -> bool {
        let (window, plan) = {
            let r = lock(&self.room);
            (
                r.context.window,
                if r.isolated() {
                    None
                } else {
                    r.context.plan(input)
                },
            )
        };
        if let Some((cut, source)) = plan {
            let summary = self
                .summarize(epoch, guidance, window, &source)
                .unwrap_or_else(|| format!("Partial history: {}", excerpt(&source, 2048)));
            let mut r = lock(&self.room);
            if r.state.epoch != epoch || r.state.guidance != guidance {
                return false;
            }
            r.context.turns.drain(..cut);
            r.context.summary = summary;
            input["summary"] = json!(r.context.summary);
            input["dialogue"] = json!(r.context.dialogue());
        }
        if obs.recent.is_empty() {
            return true;
        }
        let limit = settings(window);
        let used = units(input) + units(&json!(obs.summary));
        let budget = window.saturating_sub(limit.reserve_tokens + used);
        let size = units(&json!(obs.recent));
        if limit.should_compact(used + size, window) && obs.recent.len() > 1 {
            let cut = split(&obs.recent, budget, limit);
            let source = json!({"previous":obs.summary,"observations":&obs.recent[..cut]});
            let summary = self.summarize(epoch, guidance, window, &source);
            let r = lock(&self.room);
            if r.state.epoch != epoch || r.state.guidance != guidance {
                return false;
            }
            drop(r);
            obs.summary = summary.unwrap_or_else(|| {
                let steps: Vec<_> = obs.recent[..cut].iter().map(statuses).collect();
                excerpt(&json!({"steps":steps,"previous":obs.summary}), 2048)
            });
            obs.recent.drain(..cut);
        }
        input["tool_summary"] = json!(obs.summary);
        // 仅缩短超大结果的模型视图，保留原观察供后续摘要使用。
        let available = window.saturating_sub(limit.reserve_tokens + units(input));
        input["observations"] = json!(obs.recent);
        if units(&input["observations"]) > available
            && let Some(last) = obs.recent.last()
        {
            input["observations"] = json!([preview(last, (available as usize * 2).max(256))]);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rig_threshold_and_atomic_cut_respect_available_input() {
        let normal = settings(128_000);
        assert_eq!(normal, rig_memory::CompactionSettings::default());
        assert!(!normal.should_compact(128_000 - normal.reserve_tokens, 128_000));
        assert!(normal.should_compact(128_001 - normal.reserve_tokens, 128_000));
        assert_eq!(settings(8192).reserve_tokens, 4096);
        let groups = [json!("older"), json!("middle"), json!("newest")];
        let budget = units(&groups[1]) + units(&groups[2]);
        assert_eq!(split(&groups, budget, normal), 1);
        assert_eq!(split(&groups, budget - 1, normal), 2);
        assert_eq!(split(&groups, 0, normal), 2);
    }

    #[test]
    fn rig_builds_first_and_incremental_prompts() -> Result<(), &'static str> {
        for previous in ["", "prior-note"] {
            let input = summary_input(previous, vec![Message::user("sample history")])
                .ok_or("missing request")?;
            assert_eq!(
                input["instructions"],
                rig_memory::SUMMARIZATION_SYSTEM_PROMPT
            );
            let prompt = input["prompt"].as_str().ok_or("missing prompt")?;
            assert!(prompt.contains("sample history"));
            assert_eq!(prompt.contains("<previous-summary>"), !previous.is_empty());
            assert_eq!(prompt.contains("prior-note"), !previous.is_empty());
            assert!(input.get("tools").is_none());
        }
        Ok(())
    }

    #[test]
    fn estimates_grouped_json_as_rig_messages() {
        for row in [json!("中文🦀".repeat(500)), json!(["abc",{"id":"42"}])] {
            assert_eq!(
                units(&row),
                rig_memory::estimate_message_tokens(&rig_core::message::Message::user(
                    row.to_string()
                ))
            );
        }
    }

    #[test]
    fn short_turns_below_rig_budget_do_not_trigger_summary() {
        let mut ctx = WorkingMemory {
            window: 32768,
            ..Default::default()
        };
        for i in 0..18 {
            ctx.push(&i.to_string(), "user", "short");
        }
        assert!(ctx.plan(&json!({"dialogue":ctx.dialogue()})).is_none());
    }
    #[test]
    fn compacted_batch_keeps_every_call_and_error() {
        let batch = json!([
        {"call_id":"a","tool_call":{"name":"read","path":"sample"},"error":false,"result":{"text":"x".repeat(1024)}},
        {"call_id":"b","tool_call":{"name":"write"},"error":true,"result":{"error":"denied"}}
        ]);
        let short = preview(&batch, 256);
        assert_eq!(short[0]["call_id"], "a");
        assert_eq!(short[1]["call_id"], "b");
        assert_eq!(short[1]["error"], true);
        assert_eq!(short[0]["result"]["truncated"], true);
        assert_eq!(statuses(&batch)[1]["error"], true);
        assert!(short.to_string().len() < batch.to_string().len());
    }
    #[test]
    fn cuts_atomic_turns_and_pins_newest() -> Result<(), &'static str> {
        let mut ctx = WorkingMemory {
            window: 8192,
            ..Default::default()
        };
        for i in 0..5 {
            ctx.push(&i.to_string(), "user", &"中文".repeat(1800));
            ctx.push(&i.to_string(), "assistant", "answer");
            ctx.push(&i.to_string(), "memory_candidate", "hidden");
        }
        let input = json!({"dialogue":ctx.dialogue()});
        let (cut, source) = ctx.plan(&input).ok_or("must compact")?;
        assert!(cut > 0 && cut < 5);
        assert_eq!(source["dialogue"][0][1][1], "answer");
        assert!(!input.to_string().contains("hidden"));
        Ok(())
    }
}
