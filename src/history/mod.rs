//! Provider 原生日志的解析基础设施（历史列表、分页窗口与文本规整）。
//!
//! 对照基线 `internal/history/history.go`、`fast_index.go` 与 `window_test.go`：
//! 这一层只做与 Provider 无关的纯逻辑——预览清洗、工具输出截断、时间戳归一化、
//! 消息窗口分页，以及注入式环境查询。Provider 自身（codex/claude/pi/…）在此之上
//! 实现文件枚举与行解析，不重复实现这些规则。
//!
//! 所有函数都不访问进程全局状态：路径展开与 env 覆盖由调用方注入，时间戳按
//! 输入值解析而非读取当前时间。

use serde_json::Value;

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod devin;
pub mod grok;
pub mod incremental;
pub mod jsonl;
pub mod media;
pub mod opencode;
pub mod registry;
mod sqlite;
pub mod tool_status;
pub mod tree;
pub mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// 历史层错误。接口边界把它们转成协议错误码或本地 RPC 错误。
#[derive(Debug)]
pub enum HistoryError {
    /// 在配置的根目录下找不到该会话。
    NotFound,
    /// 文件系统读写失败。
    Io(std::io::Error),
    /// 文件内容不符合该 Provider 的格式。
    Parse(String),
    /// 工具没有结构化历史解析器。
    UnsupportedTool(String),
    /// 结构化存储（SQLite 等）读写失败。
    Storage(String),
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "conversation not found"),
            Self::Io(err) => write!(f, "io error: {err}"),
            Self::Parse(message) => write!(f, "parse error: {message}"),
            Self::UnsupportedTool(tool) => write!(f, "unsupported history tool {tool:?}"),
            Self::Storage(message) => write!(f, "storage error: {message}"),
        }
    }
}

impl std::error::Error for HistoryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for HistoryError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// 一个具体会话的存储位置（`Path` 只在本地使用，不对外发送）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Handle {
    /// Provider 名（`codex`/`claude`/`pi`/…）。
    pub provider: String,
    /// Provider 侧的会话 id。
    pub conversation_id: String,
    /// 会话文件（或数据库）路径。
    pub path: PathBuf,
    /// 会话工作目录。
    pub cwd: String,
    /// 是否可在原位续聊。
    pub resumable: bool,
}

/// 列表摘要缓存项（按 provider+路径缓存，按大小与修改时间失效）。
#[derive(Clone, Debug, PartialEq)]
pub struct CachedSummary {
    /// 命中时的文件大小。
    pub size: i64,
    /// 命中时的修改时间（Unix 纳秒）。
    pub mod_nano: i64,
    /// 解析出的会话 id（可能为空）。
    pub id: String,
    /// 解析出的 cwd。
    pub cwd: String,
    /// 生成的列表条目（id 为空时为 None）。
    pub entry: Option<crate::frames::HistoryEntry>,
}

/// 列表摘要缓存：只保存按文件大小+修改时间校验后的摘要，不做隐式全局状态。
#[derive(Debug, Default)]
pub struct SummaryCache {
    inner: Mutex<HashMap<String, CachedSummary>>,
}

impl SummaryCache {
    /// 创建空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取缓存项；文件已变化（大小或修改时间不同）则视为未命中。
    pub fn get(&self, key: &str, size: i64, mod_nano: i64) -> Option<CachedSummary> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cached = guard.get(key)?;
        if cached.size == size && cached.mod_nano == mod_nano {
            Some(cached.clone())
        } else {
            None
        }
    }

    /// 写入缓存项。
    pub fn put(
        &self,
        key: String,
        size: i64,
        mod_nano: i64,
        id: &str,
        cwd: &str,
        entry: Option<crate::frames::HistoryEntry>,
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            key,
            CachedSummary {
                size,
                mod_nano,
                id: id.to_owned(),
                cwd: cwd.to_owned(),
                entry,
            },
        );
    }
}

/// 一个 Provider 的历史解析接口。
///
/// 实现者只依赖注入的根目录与缓存，不读隐式全局状态；`watch` 等实时能力
/// 在实现增量解析后单独加。
pub trait Parser: Send + Sync {
    /// Provider 名（用于注册表键与 `tool` 字段）。
    fn provider(&self) -> &'static str;
    /// 该 Provider 的候选根目录（按顺序尝试）。
    fn roots(&self, cfg: &ToolCfg) -> Vec<PathBuf>;
    /// 枚举根目录下的会话列表。
    ///
    /// # Errors
    /// 根目录不可读或解析失败时返回错误；单个损坏文件应被跳过。
    fn list(
        &self,
        root: &Path,
        cache: &SummaryCache,
    ) -> Result<Vec<crate::frames::HistoryEntry>, HistoryError>;
    /// 在根目录下定位会话。
    ///
    /// # Errors
    /// 找不到时返回 [`HistoryError::NotFound`]。
    fn find(
        &self,
        root: &Path,
        conv_id: &str,
        cache: &SummaryCache,
    ) -> Result<Handle, HistoryError>;
    /// 获取一次解析生成的有序快照。分页与最新序号必须来自同一快照。
    ///
    /// # Errors
    /// 读取或解析失败时返回历史错误。
    fn snapshot(
        &self,
        handle: &Handle,
        cache: &incremental::TranscriptCache,
    ) -> Result<std::sync::Arc<Vec<crate::frames::Message>>, HistoryError>;

    /// 读取会话消息窗口。
    ///
    /// `cache` 用于复用已解析结果（Provider 可以忽略它，但那样每次翻页都会
    /// 整份重解析）。
    ///
    /// # Errors
    /// 文件不可读或解析失败时返回错误。
    fn messages(
        &self,
        handle: &Handle,
        after_seq: u64,
        before_seq: u64,
        limit: u32,
        cache: &crate::history::incremental::TranscriptCache,
    ) -> Result<(Vec<crate::frames::Message>, bool), HistoryError> {
        let snapshot = self.snapshot(handle, cache)?;
        Ok(paginate(&snapshot, after_seq, before_seq, limit))
    }

    /// 订阅该会话的消息变化（新增、内容改写、历史重写）。
    ///
    /// `poll` 是轮询周期，通常用 [`crate::history::watch::DEFAULT_POLL`]。
    ///
    /// # Errors
    /// 会话文件或数据库不可读时返回错误。
    fn watch(
        &self,
        handle: &Handle,
        poll: std::time::Duration,
    ) -> Result<crate::history::watch::WatchReceiver, HistoryError>;
}

/// 把任意 JSON 值转成字符串：字符串原样，其余用紧凑 JSON。
pub fn json_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// tool_result 的 content：字符串、`[{type,text}]` 数组或原样 JSON。
pub fn flatten_tool_result(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// 工具名归一化：`agy` 是 `antigravity` 的别名。
pub fn normalize_tool(tool: &str) -> &str {
    if tool == "agy" { "antigravity" } else { tool }
}

/// `HistoryEntry.preview` 的最大字符数（与基线 `MaxPreviewRunes` 一致）。
pub const MAX_PREVIEW_RUNES: usize = 160;
/// 工具输出保留的最大字节数（与基线 `MaxToolOutputBytes` 一致）。
pub const MAX_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Provider 的根目录与环境覆盖（`ToolCfg`）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCfg {
    /// 显式根目录；为空时由 Provider 的默认规则推导。
    pub root: String,
    /// 环境覆盖，优先于进程环境。
    pub env: std::collections::BTreeMap<String, String>,
    /// 用于展开 `~` 的 home 目录（注入，便于测试与隔离）。
    pub home: String,
}

impl ToolCfg {
    /// 以单个根目录构造（env 为空）。
    pub fn with_root(root: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            env: std::collections::BTreeMap::new(),
            home: String::new(),
        }
    }
}

/// 解析 Provider 根目录时要读的环境变量：先看 `cfg.env`，再回落到进程环境。
pub fn env_or(cfg: &ToolCfg, key: &str) -> String {
    if let Some(value) = cfg.env.get(key)
        && !value.is_empty()
    {
        return value.clone();
    }
    std::env::var(key).unwrap_or_default()
}

/// 按基线语义展开 `~` 与 `~/...`；未给 home 或不是 `~` 开头时原样返回。
pub fn expand_home(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_owned();
    }
    if path == "~" {
        return home.to_owned();
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return format!("{home}/{rest}");
    }
    path.to_owned()
}

/// 去掉 ANSI 转义序列（`ESC [ 参数 中间字节 终止字节`）。
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        // 只有完整的 CSI 才整体丢弃，否则保留 ESC 本身（与正则不匹配时一致）。
        let mut probe = chars.clone();
        match probe.next() {
            Some((_, '[')) => {}
            _ => {
                out.push(ch);
                continue;
            }
        }
        let mut matched = false;
        let mut stage_space = false;
        let mut advance: Vec<char> = Vec::new();
        for (_, byte) in probe.by_ref() {
            advance.push(byte);
            if !stage_space {
                if byte.is_ascii_digit() || byte == ';' || byte == '?' {
                    continue;
                }
                if ('\u{20}'..='/').contains(&byte) {
                    stage_space = true;
                    continue;
                }
            } else if ('\u{20}'..='/').contains(&byte) {
                continue;
            }
            if ('@'..='~').contains(&byte) {
                matched = true;
            }
            break;
        }
        if matched {
            for _ in 0..=advance.len() {
                chars.next();
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// 去掉行首 `#{1,6}` 加空白，以及任意位置的 `*`/`_`/`` ` ``/`~` 连续串。
fn strip_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let mut body = line;
        let hashes = line.chars().take_while(|c| *c == '#').count();
        if (1..=6).contains(&hashes) {
            let rest = &line[hashes..];
            if rest.starts_with(|c: char| c.is_whitespace()) {
                body = rest.trim_start_matches(|c: char| c.is_whitespace());
            }
        }
        for ch in body.chars() {
            if matches!(ch, '*' | '_' | '`' | '~') {
                continue;
            }
            out.push(ch);
        }
    }
    out
}

/// 生成单行纯文本预览并截到 [`MAX_PREVIEW_RUNES`] 个字符。
///
/// 依次去除 ANSI 转义、Markdown 标记，把连续空白折叠为单个空格。
pub fn preview(text: &str) -> String {
    let cleaned = strip_markdown(&strip_ansi(text));
    let joined: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim();
    if trimmed.chars().count() <= MAX_PREVIEW_RUNES {
        return trimmed.to_owned();
    }
    trimmed.chars().take(MAX_PREVIEW_RUNES).collect()
}

/// 按 [`MAX_TOOL_OUTPUT_BYTES`] 截断工具输出，返回（结果, 是否被截断）。
///
/// 截断点回退到 UTF-8 字符边界，不产生半个字符。
pub fn truncate_output(text: &str) -> (String, bool) {
    if text.len() <= MAX_TOOL_OUTPUT_BYTES {
        return (text.to_owned(), false);
    }
    let mut cut = MAX_TOOL_OUTPUT_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    (text[..cut].to_owned(), true)
}

/// 把 RFC3339 字符串、Unix 秒或 Unix 毫秒归一化为 Unix 毫秒。
///
/// 无法识别的输入返回 0（与基线一致，不推测时间）。
pub fn parse_timestamp(value: &Value) -> i64 {
    match value {
        Value::String(text) => parse_rfc3339_millis(text),
        Value::Number(number) => {
            if let Some(seconds) = number.as_i64() {
                normalize_unix(seconds)
            } else if let Some(float) = number.as_f64() {
                normalize_unix(float as i64)
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn normalize_unix(value: i64) -> i64 {
    if value > 0 && value < 1_000_000_000_000 {
        value * 1000
    } else {
        value
    }
}

/// 解析 RFC3339（含可选小数秒与时区偏移）为 Unix 毫秒；失败返回 0。
fn parse_rfc3339_millis(text: &str) -> i64 {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    let fixed = |range: std::ops::Range<usize>| -> Option<i64> {
        let slice = bytes.get(range)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<i64>().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        fixed(0..4),
        fixed(5..7),
        fixed(8..10),
        fixed(11..13),
        fixed(14..16),
        fixed(17..19),
    ) else {
        return 0;
    };
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return 0;
    }
    if !matches!(bytes.get(10), Some(b'T') | Some(b't') | Some(b' ')) {
        return 0;
    }
    if bytes.get(13) != Some(&b':') || bytes.get(16) != Some(&b':') {
        return 0;
    }
    let mut pos = 19;
    let mut millis = 0i64;
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return 0;
        }
        let digits = &text[start..pos];
        let mut scaled = String::from(digits.get(..3).unwrap_or(digits));
        while scaled.len() < 3 {
            scaled.push('0');
        }
        millis = scaled.parse::<i64>().unwrap_or(0);
    }
    let offset_seconds = match bytes.get(pos) {
        Some(b'Z') | Some(b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            let Some(offset_hour) = fixed(pos + 1..pos + 3) else {
                return 0;
            };
            let Some(offset_minute) = fixed(pos + 4..pos + 6) else {
                return 0;
            };
            let magnitude = offset_hour * 3600 + offset_minute * 60;
            if *sign == b'-' { -magnitude } else { magnitude }
        }
        _ => return 0,
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return 0;
    }
    if second > 60 {
        return 0;
    }
    let days = days_from_civil(year, month, day);
    (days * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds) * 1000 + millis
}

/// Howard Hinnant 的 `days_from_civil`：公历年月日到 1970-01-01 起的天数。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 选择消息窗口（对照基线 `paginateMessagesBefore`）。
///
/// 两种互斥模式：
/// - 前进（`before_seq == 0` 且 `after_seq > 0`）：返回 `seq > after_seq` 的最早一页；
/// - 后退（`before_seq > 0`，或两个游标都为 0）：返回 `seq < before_seq` 的最新一页，
///   仍按旧到新排列，便于客户端直接前插。
///
/// `limit == 0` 取 100，上限 500。返回（窗口, 是否还有更多）。
pub fn paginate(
    messages: &[crate::frames::Message],
    after_seq: u64,
    before_seq: u64,
    limit: u32,
) -> (Vec<crate::frames::Message>, bool) {
    let mut limit = if limit == 0 { 100 } else { limit };
    if limit > 500 {
        limit = 500;
    }
    let limit = limit as usize;
    if before_seq != 0 || after_seq == 0 {
        let end = if before_seq != 0 {
            messages.partition_point(|message| message.seq < before_seq)
        } else {
            messages.len()
        };
        let start = end.saturating_sub(limit);
        return (messages[start..end].to_vec(), start > 0);
    }
    let start = messages.partition_point(|message| message.seq <= after_seq);
    let end = messages.len().min(start + limit);
    (messages[start..end].to_vec(), end < messages.len())
}

/// 客户端已确认的历史锚点：它在某个 seq 上看到的消息身份（id 为空视为未携带）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageAnchor {
    /// 已确认的序号。
    pub seq: u64,
    /// 该序号上的消息 id。
    pub message_id: String,
}

impl MessageAnchor {
    /// 是否未携带锚点（seq 为 0 或 id 为空）。
    pub fn is_empty(&self) -> bool {
        self.seq == 0 || self.message_id.is_empty()
    }
}

/// 从有序消息里取 `seq` 处的锚点（不存在返回 None）。
pub fn anchor_at(messages: &[crate::frames::Message], seq: u64) -> Option<MessageAnchor> {
    messages
        .iter()
        .find(|message| message.seq == seq)
        .map(|message| MessageAnchor {
            seq: message.seq,
            message_id: message.id.clone(),
        })
}

/// 锚点校验：seq 处消息必须存在且 id 相同（未携带锚点视为匹配，仅供内部
/// 无锚点调用；远端 V3 入口在 `RemoteHandler` 强制锚点必填）。
///
/// 同轮工具状态推进保留消息 id，因此不会误报改写；等长替换、截断或换对话
/// 会改变 id 或使 seq 缺失，判定为改写。
pub fn anchor_matches(messages: &[crate::frames::Message], anchor: &MessageAnchor) -> bool {
    if anchor.is_empty() {
        return true;
    }
    messages
        .iter()
        .find(|message| message.seq == anchor.seq)
        .is_some_and(|message| message.id == anchor.message_id)
}

/// 尾窗：limit 为 0 取 100、上限 500。返回（尾窗消息, 是否还有更早消息）。
pub fn tail_window(
    messages: &[crate::frames::Message],
    limit: u32,
) -> (Vec<crate::frames::Message>, bool) {
    let limit = if limit == 0 { 100 } else { limit.min(500) } as usize;
    let start = messages.len().saturating_sub(limit);
    (messages[start..].to_vec(), start > 0)
}

/// 带锚点校验的分页结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnchoredPage {
    /// 本页消息（改写时是当前尾窗）。
    pub messages: Vec<crate::frames::Message>,
    /// 更早或更新方向是否还有消息。
    pub has_more: bool,
    /// 当前快照的最新序号。
    pub latest_seq: u64,
    /// 是否因锚点不匹配判定为历史改写。
    pub rewritten: bool,
}

/// 最后一条用户/助手文本的单行预览（无文本时为空串）。
pub fn last_preview(messages: &[crate::frames::Message]) -> String {
    use crate::frames::{Part, Role};
    for message in messages.iter().rev() {
        if message.role != Role::User && message.role != Role::Assistant {
            continue;
        }
        for part in &message.parts {
            if let Part::Text(text) = part
                && !text.text.trim().is_empty()
            {
                return preview(&text.text);
            }
        }
    }
    String::new()
}

/// 需要整体剔除的 CLI/IDE 注入信封标签（小写比较）。
const HARNESS_TAGS: &[&str] = &[
    "environment_context",
    "collaboration_mode",
    "skills_instructions",
    "multi_agent_role",
    "multi_agent_mode",
    "user_instructions",
    "system-reminder",
    "ide_opened_file",
    "ide_selection",
    "additional_metadata",
    "user_settings_change",
    "instructions",
    "local-command-caveat",
    "local-command-stdout",
    "command-name",
    "command-message",
    "command-args",
];

/// 标识注入信封的标签名（`permissions instructions` 与 `t3_code_*` 要单独匹配）。
fn harness_tag_name(raw: &str) -> Option<String> {
    let lowered = raw.to_ascii_lowercase();
    if HARNESS_TAGS.contains(&lowered.as_str()) {
        return Some(lowered);
    }
    let collapsed = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed == "permissions instructions" {
        return Some(collapsed);
    }
    if lowered.starts_with("t3_code_")
        && lowered[8..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && lowered.len() > 8
    {
        return Some(lowered);
    }
    None
}

/// 读取 `<name ...>` 的开标签名（返回标签名与结束位置）。
fn read_open_tag(text: &str, start: usize) -> Option<(String, usize)> {
    let rest = &text[start..];
    let mut name_end = 0usize;
    for (index, ch) in rest.char_indices() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch.is_whitespace() {
            name_end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    if name_end == 0 {
        return None;
    }
    let name_raw = &rest[..name_end];
    let close = rest.find('>')?;
    Some((name_raw.to_owned(), start + close + 1))
}

/// 清洗用户提示：剥掉 harness 注入的信封，只留真实提问。
///
/// 整条消息都是注入元数据时返回空串（对照基线 `CleanUserPrompt`）。
pub fn clean_user_prompt(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut text = if let Some(inner) = extract_tag_body(trimmed, "user_request") {
        inner.trim().to_owned()
    } else {
        trimmed.to_owned()
    };
    text = strip_harness_blocks(&text);
    text.trim().to_owned()
}

/// 取出第一个 `<tag>…</tag>` 的正文（大小写不敏感）。
fn extract_tag_body(text: &str, tag: &str) -> Option<String> {
    let lowered = text.to_ascii_lowercase();
    let open = format!("<{tag}");
    let start = lowered.find(&open)?;
    let body_start = start + lowered[start..].find('>')? + 1;
    let close = format!("</{tag}>");
    let end = lowered[body_start..].find(&close)? + body_start;
    Some(text[body_start..end].to_owned())
}

/// 删除所有注入信封块（含标签本身）。
fn strip_harness_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        let Some(offset) = text[index..].find('<') else {
            out.push_str(&text[index..]);
            break;
        };
        let tag_start = index + offset;
        out.push_str(&text[index..tag_start]);
        let Some((name_raw, open_end)) = read_open_tag(text, tag_start + 1) else {
            out.push('<');
            index = tag_start + 1;
            continue;
        };
        let Some(name) = harness_tag_name(name_raw.trim()) else {
            out.push('<');
            index = tag_start + 1;
            continue;
        };
        let lowered = text.to_ascii_lowercase();
        let close = format!("</{name}");
        match lowered[open_end..].find(&close) {
            Some(found) => {
                let close_start = open_end + found;
                match text[close_start..].find('>') {
                    Some(end) => index = close_start + end + 1,
                    None => {
                        out.push('<');
                        index = tag_start + 1;
                    }
                }
            }
            None => {
                out.push('<');
                index = tag_start + 1;
            }
        }
    }
    out
}
