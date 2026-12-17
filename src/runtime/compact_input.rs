//! 手动压缩期间的输入交接。读线程只投递信号，绝不等待自己读取的 RPC 响应。

use super::{AgentSession, RuntimeError, compact::CompactError, lock};
use crate::frames::{Part, Role, SystemEventPart, TextPart};
use serde_json::{Value, json};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(180);
const ACK: Duration = Duration::from_secs(30);

pub(super) struct Batch {
    seq: u64,
    id: String,
    inputs: Vec<String>,
    bytes: usize,
    stopped: bool,
    done: mpsc::SyncSender<bool>,
}

impl AgentSession {
    // 仅输入端使用 input_gate。读线程可单独取 compact_batch，不得反向加锁。
    pub(super) fn submit(
        self: &Arc<Self>,
        text: &str,
        send: impl FnOnce() -> Result<(), RuntimeError>,
    ) -> Result<(), RuntimeError> {
        let trimmed = text.trim();
        if let Some(args) = trimmed.strip_prefix("/compact")
            && (args.is_empty() || args.starts_with(char::is_whitespace))
        {
            let (started, detail) = self.compact(args.trim())?;
            return if started {
                Ok(())
            } else {
                Err(RuntimeError::Unsupported(detail))
            };
        }
        let _gate = lock(&self.input_gate);
        if self.is_closed() {
            return Err(RuntimeError::Closed);
        }
        let mut queue = lock(&self.compact_batch);
        let Some(batch) = queue.as_mut() else {
            drop(queue);
            return send();
        };
        if batch.stopped || batch.inputs.len() >= 32 || text.len() > 256 * 1024 - batch.bytes {
            return Err(RuntimeError::QueueUnavailable);
        }
        batch.bytes += text.len();
        batch.inputs.push(text.to_owned());
        let event = SystemEventPart {
            kind: "compact_started".into(),
            title: super::compact::COMPACT_STARTED_TITLE.into(),
            detail: format!("{} 条消息等待发送", batch.inputs.len()),
            is_error: false,
        };
        self.inner.update_message(
            batch.seq,
            Role::System,
            &batch.id,
            &self.inner.config().model,
            vec![Part::SystemEvent(event)],
            0,
        );
        Ok(())
    }

    /// 发起原生手动压缩，返回是否已受理及事件标识或忙碌提示。
    ///
    /// # Errors
    /// 会话已关闭、驱动不支持或无法启动等待任务时返回错误。
    pub fn compact(self: &Arc<Self>, instructions: &str) -> Result<(bool, String), RuntimeError> {
        let _gate = lock(&self.input_gate);
        let codex = match self.inner.tool().as_str() {
            "codex" => true,
            "pi" | "omp" => false,
            _ => return Err(RuntimeError::Unsupported("compact".into())),
        };
        let model = self.inner.config().model;
        let (seq, id) = match self.inner.begin_compact(&model, instructions) {
            Ok(info) => info,
            Err(CompactError::Busy) => {
                return Ok((false, super::compact::COMPACT_BUSY_DETAIL.into()));
            }
            Err(CompactError::Closed) => return Err(RuntimeError::Closed),
        };
        let (done, rx) = mpsc::sync_channel(1);
        *lock(&self.compact_batch) = Some(Batch {
            seq,
            id: id.clone(),
            inputs: Vec::new(),
            bytes: 0,
            stopped: false,
            done,
        });
        let agent = Arc::clone(self);
        let focus = instructions.to_owned();
        if let Err(err) = std::thread::Builder::new()
            .name("compact".into())
            .spawn(move || {
                let result = agent.run_compact(codex, &focus, rx);
                agent.finish_batch(result, codex);
            })
        {
            lock(&self.compact_batch).take();
            self.inner.finish_compact(&model, "无法启动压缩任务", 0);
            return Err(err.into());
        }
        Ok((true, id))
    }

    fn run_compact(
        &self,
        codex: bool,
        focus: &str,
        rx: mpsc::Receiver<bool>,
    ) -> Result<bool, RuntimeError> {
        let started = Instant::now();
        let id = self.next_request_id();
        if lock(&self.compact_batch).as_ref().is_none_or(|b| b.stopped) {
            return Ok(false);
        }
        if !codex {
            let line = json!({"id":id,"type":"compact","customInstructions":focus});
            let reply = self.rpc_request(&line.to_string(), id, DEADLINE)?;
            return Ok(reply["success"] == true);
        }
        let line = self.with_driver(|d| {
            d.as_any_mut()?
                .downcast_mut::<super::codex::CodexDriver>()?
                .compact_line(id)
        });
        let Some(line) = line else {
            return Ok(false);
        };
        let reply = self.rpc_request(&line, id, ACK)?;
        if reply.get("result").is_none() || reply["error"].is_object() {
            return Ok(false);
        }
        rx.recv_timeout(DEADLINE.saturating_sub(started.elapsed()))
            .map_err(|_| RuntimeError::TimedOut("compact".into()))
    }

    pub(super) fn stop_batch(&self) {
        if let Some(batch) = lock(&self.compact_batch).as_mut() {
            batch.stopped = true;
        }
    }

    fn finish_batch(&self, result: Result<bool, RuntimeError>, codex: bool) {
        let _gate = lock(&self.input_gate);
        let Some(batch) = lock(&self.compact_batch).take() else {
            return;
        };
        if codex {
            self.with_driver(|d| {
                if let Some(driver) = d
                    .as_any_mut()
                    .and_then(|v| v.downcast_mut::<super::codex::CodexDriver>())
                {
                    driver.end_compact();
                }
            });
        }
        let config = self.inner.config();
        let reason = if batch.stopped {
            "压缩已停止"
        } else {
            match result {
                Ok(true) => "",
                Ok(false) => "压缩失败或已中断",
                Err(_) => "未收到压缩完成确认",
            }
        };
        self.inner.finish_compact(
            &config.model,
            reason,
            config.context_usage.map_or(0, |usage| usage.used_tokens),
        );
        if batch.inputs.is_empty() {
            return;
        }
        if !reason.is_empty() {
            self.report_batch(&batch, "未发送");
            return;
        }
        let id = self.next_request_id();
        let mut line = if codex {
            let thread = self
                .inner
                .proto_session()
                .conversation
                .map(|c| c.id)
                .unwrap_or_default();
            let input: Vec<Value> = batch
                .inputs
                .iter()
                .map(|s| json!({"type":"text","text":s}))
                .collect();
            json!({"jsonrpc":"2.0","id":id,"method":"turn/start","params":{"threadId":thread,"input":input}})
        } else {
            if batch.inputs.len() > 1 {
                self.with_driver(|d| {
                    if let Some(pi) = d
                        .as_any_mut()
                        .and_then(|v| v.downcast_mut::<super::pi::PiDriver>())
                    {
                        pi.expect_batch(&batch.inputs);
                    }
                });
            }
            json!({"type":"prompt","id":id,"message":batch.inputs.join("\n\n")})
        };
        if codex {
            self.with_driver(|d| {
                if let Some(driver) = d
                    .as_any_mut()
                    .and_then(|v| v.downcast_mut::<super::codex::CodexDriver>())
                {
                    driver.apply_selection(&mut line["params"]);
                    driver.stage_prompt(id, batch.inputs.clone(), false);
                }
            });
        }
        let response = self.rpc_request(&line.to_string(), id, ACK);
        if codex
            && !self.with_driver(|d| {
                d.as_any_mut()
                    .and_then(|v| v.downcast_mut::<super::codex::CodexDriver>())
                    .is_some_and(|d| d.discard_prompt(id))
            })
        {
            return; // 读线程已按序确认。
        }
        match response {
            Ok(reply) if codex && reply.get("result").is_some() && !reply["error"].is_object() => {
                self.record_inputs(&batch);
            }
            Ok(reply) if !codex && reply["success"] == true => {} // Pi 通过 message_end 回显。
            Ok(_) => self.report_batch(&batch, "被拒绝，未发送"),
            Err(_) => self.report_batch(&batch, "提交未确认，请核对后再重试"),
        }
    }

    fn record_inputs(&self, batch: &Batch) {
        for text in &batch.inputs {
            self.inner.append_message(
                Role::User,
                "",
                "",
                vec![Part::Text(TextPart { text: text.clone() })],
                0,
            );
        }
    }

    pub(super) fn report_batch(&self, batch: &Batch, reason: &str) {
        if batch.inputs.is_empty() {
            return;
        }
        self.record_inputs(batch);
        let notice = SystemEventPart {
            kind: "compact_input_failed".into(),
            title: format!("压缩期间的 {} 条消息{}", batch.inputs.len(), reason),
            detail: "可复制上方原文".into(),
            is_error: true,
        };
        self.inner
            .append_message(Role::System, "", "", vec![Part::SystemEvent(notice)], 0);
    }

    pub(super) fn compact_done(&self, ok: bool) {
        if let Some(batch) = lock(&self.compact_batch).as_ref() {
            let _ = batch.done.try_send(ok);
        }
    }
}
