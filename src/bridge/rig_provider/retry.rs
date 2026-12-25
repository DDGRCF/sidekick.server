//! 一次模型推理共用原有截止时间。仅重试尚未交给执行器的采样。
//! 次数和基数取自 Pi，退避抖动参考 Codex，错误分类及服务端等待时间使用 Rig。
use super::{Failure, Prompt, Provider, Reply};
use std::time::{Duration, SystemTime};

pub(super) struct AttemptError {
    failure: Failure,
    retry: bool,
    after: Option<Duration>,
}
impl From<Failure> for AttemptError {
    fn from(failure: Failure) -> Self {
        Self {
            failure,
            retry: false,
            after: None,
        }
    }
}
impl From<rig_core::ProviderError> for AttemptError {
    fn from(e: rig_core::ProviderError) -> Self {
        let retry = e.is_retryable();
        let after = if retry {
            e.report().retry_after(SystemTime::now())
        } else {
            None
        };
        let failure = Failure::from(e);
        Self {
            failure,
            retry,
            after,
        }
    }
}
#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub(super) retries: u32,
    pub(super) base: Duration,
}
pub(super) const DEFAULT: Policy = Policy {
    retries: 3,
    base: Duration::from_secs(2),
};
impl Policy {
    fn delay(self, n: u32, e: &AttemptError, remaining: Duration) -> Option<Duration> {
        if !e.retry || n >= self.retries {
            return None;
        }
        let base = self.base.checked_mul(1u32.checked_shl(n)?)?;
        let jitter =
            getrandom::u32().map_or(1.0, |x| 0.9 + 0.2 * (f64::from(x) / f64::from(u32::MAX)));
        let wait = base.mul_f64(jitter).max(e.after.unwrap_or_default());
        (wait < remaining).then_some(wait)
    }
}
impl Provider {
    pub(super) async fn sample(
        &self,
        body: &Prompt,
        policy: Policy,
        deadline: tokio::time::Instant,
        cancelled: &impl Fn() -> bool,
        update: &mut impl FnMut(&str),
    ) -> Reply {
        let mut n = 0;
        loop {
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            let err = match self.stream(body, update).await {
                Ok(response) => return Ok(response),
                Err(e) => e,
            };
            let Some(delay) = policy.delay(
                n,
                &err,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            ) else {
                return Err(err.failure);
            };
            n += 1;
            // 丢弃失败尝试的临时内容。已提交的调用和工具结果仍在原 Prompt 中。
            eprintln!(
                "rig retry kind={} attempt={} delay_ms={}",
                err.failure.notice(),
                n,
                delay.as_millis()
            );
            update(&format!("正在重新连接模型服务（{n}/{}）…", policy.retries));
            tokio::time::sleep(delay).await;
            update("");
        }
    }
}
#[test]
fn respects_retry_hints_limits_and_cancellation() {
    let mut e = AttemptError {
        failure: Failure::RateLimit,
        retry: true,
        after: Some(Duration::from_secs(17)),
    };
    assert_eq!(DEFAULT.delay(0, &e, Duration::from_secs(60)), e.after);
    assert!(DEFAULT.delay(0, &e, Duration::from_secs(10)).is_none());
    assert!(DEFAULT.delay(3, &e, Duration::from_secs(60)).is_none());
    e.retry = false;
    assert!(DEFAULT.delay(0, &e, Duration::from_secs(60)).is_none());
    assert!(AttemptError::from(rig_core::ProviderError::Truncated).retry);
}
