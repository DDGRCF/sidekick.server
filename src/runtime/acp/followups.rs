//! ACP 更新只携带会话编号。所有 ACP 驱动同一时间只写入一个 prompt，
//! 下一条须等上条响应和正文都落入会话。停止与推进共用输入锁。

use super::{AcpDriver, AcpSession, ActivePrompt};
use crate::frames::{Part, Role, SystemEventPart, TextPart};
use crate::runtime::{AgentSession, RuntimeError, lock};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Followups {
    pending: VecDeque<String>,
    pub(super) cancelling: bool,
    cancel_guard: Option<std::sync::mpsc::Sender<()>>,
    awaiting_delivery: bool,
}

impl AcpDriver {
    fn begin_prompt(&mut self, id: String, text: String) -> String {
        self.steering.begin();
        self.tool_messages.clear();
        let line = self.prompt_line(&id, &text);
        self.active_prompt = Some(ActivePrompt {
            id,
            input: Some(text),
            segment: 0,
        });
        line
    }

    fn enqueue(&mut self, text: &str) -> Result<(), RuntimeError> {
        if self.followups.cancelling {
            return Err(RuntimeError::Unsupported("ACP turn in progress".into()));
        }
        let pending = &mut self.followups.pending;
        if pending.len() >= 16
            || text.len() > 256 * 1024 - pending.iter().map(String::len).sum::<usize>()
        {
            return Err(RuntimeError::QueueUnavailable);
        }
        pending.push_back(text.to_owned());
        Ok(())
    }

    pub(super) fn stop_followups(&mut self) -> VecDeque<String> {
        self.followups.cancelling = self.active_prompt.is_some();
        std::mem::take(&mut self.followups.pending)
    }
}

impl AcpSession {
    pub(super) fn cancel_active_turn(&self) -> Result<(), RuntimeError> {
        let agent = &self.agent;
        let _gate = lock(&agent.input_gate);
        let plan = agent
            .with_driver(|driver| {
                let driver = driver.as_any_mut()?.downcast_mut::<AcpDriver>()?;
                if driver.followups.cancelling {
                    return Some(None);
                }
                let turn = driver.active_prompt.as_ref().map(|p| p.id.clone());
                let pending = driver.stop_followups();
                Some(Some((driver.cancel_line(), pending, turn)))
            })
            .ok_or(RuntimeError::Closed)?;
        let Some((line, cancelled, turn)) = plan else {
            return Ok(());
        };
        let now = crate::runtime::usage::unix_ms_now();
        agent.note_cancelled(cancelled, now);
        if let Some(turn) = turn {
            agent.arm_cancel_deadline(turn)?;
        }
        agent
            .write_raw(&line)
            .inspect_err(|_| agent.close("ACP cancel write failed"))?;
        // 有些工具会等到提问或审批返回后才处理取消。按原 id 撤销，不发送用户输入。
        for req in agent.session().pending_requests() {
            match agent.respond_once(
                &req.request_id,
                &crate::frames::RespondRuntimeRequestResponse::Cancel(Default::default()),
                now,
            ) {
                Ok(())
                | Err(
                    crate::runtime::response::ResponseError::Missing
                    | crate::runtime::response::ResponseError::Unsupported,
                ) => {}
                Err(crate::runtime::response::ResponseError::Write(e)) => return Err(e),
                Err(crate::runtime::response::ResponseError::Invalid) => {
                    return Err(RuntimeError::Unsupported("invalid ACP cancellation".into()));
                }
            }
        }
        Ok(())
    }

    /// 只等待管道写入或进入有界队列，读取线程继续处理审批和流式更新。
    ///
    /// # Errors
    /// 会话已关闭、正在停止、队列已满或写入失败。
    pub fn submit_prompt(&self, text: &str) -> Result<(), RuntimeError> {
        self.submit_input(text, false)
    }

    /// 有原生能力时按请求插话，否则沿用串行队列。
    ///
    /// # Errors
    /// 正在审批或停止、队列已满、会话关闭或写入失败。
    pub fn submit_input(&self, text: &str, steer: bool) -> Result<(), RuntimeError> {
        let agent = &self.agent;
        let _gate = lock(&agent.input_gate);
        let line = agent.with_driver(|driver| {
            if agent.is_closed() {
                return Err(RuntimeError::Closed);
            }
            let driver = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<AcpDriver>())
                .ok_or(RuntimeError::Closed)?;
            if driver.active_prompt.is_some() {
                if steer
                    && let Some((line, events)) =
                        driver.steer_line(agent.next_request_id().to_string(), text)?
                {
                    agent.apply(events, crate::runtime::usage::unix_ms_now());
                    return Ok(Some(line));
                }
                driver.enqueue(text)?;
                return Ok(None);
            }
            Ok::<_, RuntimeError>(Some(
                driver.begin_prompt(agent.next_request_id().to_string(), text.to_owned()),
            ))
        })?;
        if let Some(line) = line {
            agent.write_acp_prompt(&line)?;
            // 输入锁保证完成事件不会先切回空闲。这里只报告在途状态，
            // 用户消息仍由 accept_input 在收到 Agent 事件后确认。
            agent
                .inner
                .set_running(true, crate::runtime::usage::unix_ms_now());
        }
        Ok(())
    }
}

impl AgentSession {
    // 每轮至多一个看门狗。正常结束时丢弃发送端，立即唤醒并释放等待线程。
    fn arm_cancel_deadline(self: &std::sync::Arc<Self>, turn: String) -> Result<(), RuntimeError> {
        use std::sync::mpsc::{self, RecvTimeoutError};
        let (tx, rx) = mpsc::channel();
        self.with_driver(|d| {
            if let Some(driver) = d.as_any_mut().and_then(|d| d.downcast_mut::<AcpDriver>()) {
                driver.followups.cancel_guard = Some(tx);
            }
        });
        let weak = std::sync::Arc::downgrade(self);
        let started = std::time::Instant::now();
        std::thread::Builder::new()
            .name("acp-cancel".into())
            .spawn(move || {
                let wait = std::time::Duration::from_secs(2).saturating_sub(started.elapsed());
                if rx.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                let Some(agent) = weak.upgrade() else {
                    return;
                };
                let _gate = lock(&agent.input_gate);
                let stuck = agent.with_driver(|d| {
                    d.as_any_mut()
                        .and_then(|d| d.downcast_mut::<AcpDriver>())
                        .is_some_and(|d| {
                            d.followups.cancelling
                                && !d.between_prompts
                                && d.active_prompt.as_ref().is_some_and(|p| p.id == turn)
                        })
                });
                if stuck && !agent.is_closed() {
                    agent.close("ACP cancel timed out");
                }
            })
            .inspect_err(|_| self.close("ACP cancel timer unavailable"))?;
        Ok(())
    }

    fn write_acp_prompt(&self, line: &str) -> Result<(), RuntimeError> {
        self.write_raw(line)
            .inspect_err(|_| self.close("ACP prompt write failed"))
    }

    pub(in crate::runtime) fn advance_acp(&self, success: bool, now_ms: i64) {
        let _gate = lock(&self.input_gate);
        let (line, cancelled) = self.with_driver(|driver| {
            let Some(driver) = driver
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<AcpDriver>())
            else {
                return (None, VecDeque::new());
            };
            driver.active_prompt = None;
            driver.followups.awaiting_delivery = false;
            driver.followups.cancelling = false;
            driver.followups.cancel_guard = None;
            if !success {
                return (None, driver.stop_followups());
            }
            let line = driver
                .followups
                .pending
                .pop_front()
                .map(|text| driver.begin_prompt(self.next_request_id().to_string(), text));
            driver.followups.awaiting_delivery = line.is_some();
            (line, VecDeque::new())
        });
        self.note_cancelled(cancelled, now_ms);
        if let Some(line) = line {
            let _ = self.write_acp_prompt(&line);
        } else {
            self.inner.set_running(false, now_ms);
        }
    }

    pub(in crate::runtime) fn drain_acp(&self, now_ms: i64) {
        let (unknown, cancelled) = self
            .with_driver(|driver| {
                let driver = driver.as_any_mut()?.downcast_mut::<AcpDriver>()?;
                // 首条输入由调用方处理写入失败。后续输入已经应答，断开时要交还未确认的原文。
                let unknown = if driver.followups.awaiting_delivery {
                    driver
                        .active_prompt
                        .as_mut()
                        .and_then(|turn| turn.input.take())
                } else {
                    None
                };
                Some((unknown, driver.stop_followups()))
            })
            .unwrap_or_default();
        if let Some(text) = unknown {
            self.note_unknown(text, now_ms);
        }
        self.note_cancelled(cancelled, now_ms);
    }

    pub(in crate::runtime) fn note_unknown(&self, text: String, now_ms: i64) {
        self.inner.append_message(
            Role::User,
            "",
            "",
            vec![Part::Text(TextPart { text })],
            now_ms,
        );
        self.inner.append_message(
            Role::System,
            "",
            "",
            vec![Part::SystemEvent(SystemEventPart {
                kind: "queued_input_unknown".into(),
                title: "上条消息的送达状态未知".into(),
                detail: "请先核对历史记录，避免重复发送".into(),
                is_error: true,
            })],
            now_ms,
        );
    }

    pub(in crate::runtime) fn note_cancelled(&self, pending: VecDeque<String>, now_ms: i64) {
        let count = pending.len();
        if count == 0 {
            return;
        }
        for text in pending {
            self.inner.append_message(
                Role::User,
                "",
                "",
                vec![Part::Text(TextPart { text })],
                now_ms,
            );
        }
        let notice = SystemEventPart {
            kind: "queued_input_cancelled".into(),
            title: format!("已取消 {count} 条排队消息，未发送给 Agent"),
            detail: "可复制上方原文".into(),
            is_error: true,
        };
        self.inner.append_message(
            Role::System,
            "",
            "",
            vec![Part::SystemEvent(notice)],
            now_ms,
        );
    }
}
