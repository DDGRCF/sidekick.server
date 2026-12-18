//! ACP 更新只携带会话编号。所有 ACP 驱动同一时间只写入一个 prompt，
//! 下一条须等上条响应和正文都落入会话。停止与推进共用输入锁。

use super::{AcpDriver, AcpSession, ActivePrompt};
use crate::frames::{Part, Role, SystemEventPart, TextPart};
use crate::runtime::{AgentSession, RuntimeError, lock};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct Followups {
    pending: VecDeque<String>,
    cancelling: bool,
    awaiting_delivery: bool,
}

impl AcpDriver {
    fn begin_prompt(&mut self, id: String, text: String) -> String {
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
    /// 只等待管道写入或进入有界队列，读取线程继续处理审批和流式更新。
    ///
    /// # Errors
    /// 会话已关闭、正在停止、队列已满或写入失败。
    pub fn submit_prompt(&self, text: &str) -> Result<(), RuntimeError> {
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
                    title: "连接已关闭，上条消息的送达状态未知".into(),
                    detail: "请先核对历史记录，避免重复发送".into(),
                    is_error: true,
                })],
                now_ms,
            );
        }
        self.note_cancelled(cancelled, now_ms);
    }

    pub(super) fn note_cancelled(&self, pending: VecDeque<String>, now_ms: i64) {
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
