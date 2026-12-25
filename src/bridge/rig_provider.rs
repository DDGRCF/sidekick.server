//! Rig 官方模型。只从 Bridge 的受信任配置选择服务商，手机和模型均不能改地址或凭据。
mod catalog;
mod http;
mod retry;
#[cfg(test)]
pub(super) mod tests;
use futures_util::StreamExt;
use rig_core::{
    catalog::ModelFacts,
    completion::{CompletionRequest, CompletionResponse, ToolDefinition},
    http_client::{DynHttpClient, Uri},
    message::{
        AssistantContent, AssistantMessage, Message, StopReason, ToolCall, ToolResultContent,
    },
    providers::{
        gemini,
        registry::{ProviderConfig, ProviderId},
    },
    streaming::{Item, StreamEvent},
};
use serde_json::Value;
use std::sync::Arc;
use std::{fs::File, io::Read, os::unix::fs::PermissionsExt, path::Path, time::Duration};

/// 单次模型请求。上下文估算、模型编码和调用校验共用同一组工具。
pub(super) struct Prompt {
    pub(super) system: &'static str,
    pub(super) input: Value,
    pub(super) tools: Vec<ToolDefinition>,
    pub(super) history: Vec<Arc<Message>>,
}

/// 批次内与调用编号一一对应的脱敏回执。
pub(super) struct Receipt {
    pub(super) call: ToolCall,
    pub(super) result: Value,
    pub(super) error: bool,
}

impl Prompt {
    pub(super) fn text(system: &'static str, input: Value) -> Self {
        Self {
            system,
            input,
            tools: Vec::new(),
            history: Vec::new(),
        }
    }
}

/// 工作区仅转发固定分类，不传递服务商原文、认证信息或请求头。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Failure {
    Config,
    Auth,
    Timeout,
    RateLimit,
    Request,
    Unavailable,
    Network,
    Refused,
    Invalid,
    Cancelled,
}

impl Failure {
    pub(super) fn notice(self) -> &'static str {
        match self {
            Self::Config => "model_config",
            Self::Auth => "model_auth",
            Self::Timeout => "model_timeout",
            Self::RateLimit => "model_rate_limit",
            Self::Request => "model_request",
            Self::Unavailable => "model_unavailable",
            Self::Network => "model_network",
            Self::Refused => "model_refused",
            Self::Invalid => "inference_failed",
            Self::Cancelled => "stopped",
        }
    }
}

impl From<rig_core::ProviderError> for Failure {
    fn from(error: rig_core::ProviderError) -> Self {
        use rig_core::ErrorKind;
        if let rig_core::ProviderError::Http(source) = &error {
            return http::classify(source);
        }
        match error.provider_response_status().map(|s| s.as_u16()) {
            Some(401 | 403) => Self::Auth,
            Some(408 | 504) => Self::Timeout,
            Some(429) => Self::RateLimit,
            Some(500..=599) => Self::Unavailable,
            Some(400..=499) => Self::Request,
            _ => match error.kind() {
                ErrorKind::Http => Self::Network,
                ErrorKind::Timeout => Self::Timeout,
                ErrorKind::Cancelled => Self::Cancelled,
                ErrorKind::Request | ErrorKind::Url => Self::Request,
                ErrorKind::Denied => Self::Refused,
                _ if error.report().refusal => Self::Refused,
                _ => Self::Invalid,
            },
        }
    }
}

pub(super) type Reply = Result<CompletionResponse, Failure>;

struct Provider {
    config: ProviderConfig,
    model: String,
    origin: Uri,
}

fn key(path: &Path) -> Option<String> {
    use rustix::fs::{Mode, OFlags, open};
    if !path.is_absolute() {
        return None;
    }
    let file = File::from(
        open(
            path,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .ok()?,
    );
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return None;
    }
    let mut raw = String::new();
    file.take(4097).read_to_string(&mut raw).ok()?;
    let value = raw.trim();
    (!value.is_empty() && raw.len() <= 4096 && value.bytes().all(|b| b.is_ascii_graphic()))
        .then(|| value.to_owned())
}

fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 256
        && !model.split('/').any(|part| matches!(part, "" | "." | ".."))
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._/:".contains(&b))
}

impl Provider {
    fn new(selection: &str, secret: String) -> Option<Self> {
        let (vendor, model) = selection.split_once('/')?;
        if !valid_model(model) {
            return None;
        }
        Self::from_config(model, Self::preset(vendor, secret)?)
    }

    fn preset(vendor: &str, secret: String) -> Option<ProviderConfig> {
        if secret.is_empty() || matches!(vendor, "copilot" | "chatgpt" | "azure") {
            return None;
        }
        let name = if vendor == "gemini" {
            gemini::PROVIDER_NAME
        } else {
            vendor
        };
        let config = ProviderId::catalog(name)?.config(secret)?;
        config.base_url().starts_with("https://").then_some(config)
    }

    fn from_config(model: &str, config: ProviderConfig) -> Option<Self> {
        let origin: Uri = config.base_url().parse().ok()?;
        if origin.host()?.is_empty() || origin.scheme_str() != Some("https") {
            return None;
        }
        Some(Self {
            config,
            model: model.to_owned(),
            origin,
        })
    }

    async fn stream(
        &self,
        body: &Prompt,
        update: &mut impl FnMut(&str),
    ) -> Result<CompletionResponse, retry::AttemptError> {
        let client = DynHttpClient::new(http::Transport(self.origin.clone()));
        let model = self
            .config
            .completion_model(&self.model, client, ModelFacts::default());
        let mut input = request(body);
        // Anthropic 对目录外模型也要求显式的输出上限，沿用协调器 8192 的答复限额。
        if matches!(self.config, ProviderConfig::Anthropic(_)) {
            input = input.max_tokens(8192);
        }
        let mut stream = model.stream(input)?;
        let mut text = String::new();
        let mut argument_bytes = 0usize;
        while let Some(item) = stream.next().await {
            match item? {
                Item::Event(StreamEvent::Text { text: delta, .. }) => {
                    if text.len() + delta.len() > 8192 {
                        return Err(Failure::Invalid.into());
                    }
                    text.push_str(&delta);
                    update(&text);
                }
                Item::Event(StreamEvent::Arguments { json, .. }) => {
                    argument_bytes = argument_bytes
                        .checked_add(json.len())
                        .ok_or(Failure::Invalid)?;
                    if argument_bytes > 64 * 1024 {
                        return Err(Failure::Invalid.into());
                    }
                }
                _ => {}
            }
        }
        let response = stream.finish().await?;
        match response.stop() {
            StopReason::Stop | StopReason::ToolUse => Ok(response),
            StopReason::Length if response.tool_calls().next().is_some() => Ok(response),
            StopReason::Aborted(_) => Err(Failure::Cancelled.into()),
            StopReason::Error(_)
                if response.finish_reason()
                    == Some(rig_core::completion::FinishReason::ContentFilter) =>
            {
                Err(Failure::Refused.into())
            }
            _ => Err(Failure::Invalid.into()),
        }
    }

    fn run(
        &self,
        body: &Prompt,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
        update: &mut impl FnMut(&str),
    ) -> Reply {
        self.run_policy(body, timeout, cancelled, update, retry::DEFAULT)
    }

    fn run_policy(
        &self,
        body: &Prompt,
        timeout: Duration,
        cancelled: &impl Fn() -> bool,
        update: &mut impl FnMut(&str),
        policy: retry::Policy,
    ) -> Reply {
        if cancelled() {
            return Err(Failure::Cancelled);
        }
        if timeout.is_zero() {
            return Err(Failure::Timeout);
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(Failure::Unavailable);
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Failure::Unavailable)?;
        rt.block_on(async {
            let deadline=tokio::time::Instant::now()+timeout;
            let future=self.sample(body,policy,deadline,cancelled,update);
            tokio::pin!(future);
            let limit = tokio::time::sleep_until(deadline);
            tokio::pin!(limit);
            loop {
                tokio::select! {
                    biased;
                    _=&mut limit=>return Err(Failure::Timeout),
                    result=&mut future=>return if cancelled(){Err(Failure::Cancelled)}else{result},
                    _=tokio::time::sleep(Duration::from_millis(50))=>if cancelled(){return Err(Failure::Cancelled);},
                }
            }
        })
    }
}

pub(super) fn options() -> Vec<crate::frames::ModelOption> {
    catalog::Directory::discover().options()
}

pub(super) fn configured() -> bool {
    Path::new("/usr/bin/curl")
        .metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        && (std::env::var_os("DOCKLET_RIG_PI_DIR").is_some() || !options().is_empty())
}

#[cfg(not(test))]
pub(super) fn send(
    selected: &str,
    body: &Prompt,
    timeout: Duration,
    cancelled: &impl Fn() -> bool,
    update: &mut impl FnMut(&str),
) -> Reply {
    catalog::Directory::discover()
        .resolve(selected)
        .ok_or(Failure::Config)?
        .run(body, timeout, cancelled, update)
}

// 历史只使用 Bridge 已经脱敏的回执，不把原始写入参数、思考过程带入下一轮。
fn request(body: &Prompt) -> CompletionRequest {
    let input = &body.input;
    let prompt = input
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| input.to_string());
    let mut req = CompletionRequest::new(Message::user(prompt))
        .preamble(body.system)
        .tools(body.tools.clone());
    // CompletionRequest::message 在提示前插入，回放实际发生在提示之后。
    req.chat_history.extend(body.history.iter().cloned());
    req
}

/// 一个助手工具批次和对应结果是不可拆分的切分单元。直接复用到摘要、预算估计和下一次推理。
pub(super) type Exchange = [Arc<Message>; 2];

pub(super) fn exchange(rows: Vec<Receipt>) -> Exchange {
    let (calls, results) = rows
        .into_iter()
        .map(|row| {
            let mut result = row
                .call
                .result(vec![ToolResultContent::Json { value: row.result }]);
            result.is_error = row.error;
            (AssistantContent::ToolCall(row.call), result)
        })
        .unzip();
    [
        Arc::new(Message::Assistant(AssistantMessage::new(calls))),
        Arc::new(Message::tool_results(results)),
    ]
}
