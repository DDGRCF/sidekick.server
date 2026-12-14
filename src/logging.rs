//! 结构化日志：级别解析、文本/JSON 输出与查询参数脱敏（P1.3）。
//!
//! 对照 Go 基线 `internal/logging`（slog）。与基线语义对齐之处：
//! 未知级别回退 Info、格式大小写不敏感且仅 `json` 为 JSON、低于阈值
//! 的记录被丢弃、debug 级别配置下每条记录携带来源位置、
//! [`crate::logging::redact_query`] 对凭据类路径丢弃全部查询串。
//!
//! 与基线的差异（有意）：不设进程级全局 logger，调用方显式持有
//! [`crate::logging::Logger`] 并通过其写入器输出；属性仅限调用方显式列出的
//! [`crate::logging::LogValue`]，不记录正文、令牌或原始工具参数。JSON 记录字段名
//! 与时间格式（UTC RFC3339）与 slog 一致，文本记录沿用 slog 的
//! `time=… level=… msg=… k=v` 形式，但来源仅含 `file:line`。

use std::fmt;
use std::io::{self, Write};
use std::panic::Location;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 日志级别，序数即过滤阈值的比较顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    /// debug（最低）。
    Debug,
    /// info，未知配置字符串的回退级别。
    Info,
    /// warn。
    Warn,
    /// error（最高）。
    Error,
}

impl Level {
    /// slog 风格的大写级别名。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 输出格式：文本行或单行 JSON。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogFormat {
    /// `time=… level=… msg=… k=v` 文本行（默认）。
    Text,
    /// 单行 JSON 对象。
    Json,
}

/// 把配置字符串解析为级别（对照 Go `ParseLevel`）。
///
/// 先修剪空白并转小写：`debug`、`warn`/`warning`、`error` 分别映射
/// 对应级别，其余任何值（含空串、`info`、拼写错误）回退 [`Level::Info`]，
/// 不因配置笔误拒绝启动。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::logging::{parse_level, Level};
///
/// assert_eq!(parse_level("DEBUG"), Level::Debug);
/// assert_eq!(parse_level(" warning "), Level::Warn);
/// assert_eq!(parse_level("bogus"), Level::Info);
/// ```
pub fn parse_level(level: &str) -> Level {
    match level.trim().to_ascii_lowercase().as_str() {
        "debug" => Level::Debug,
        "warn" | "warning" => Level::Warn,
        "error" => Level::Error,
        _ => Level::Info,
    }
}

/// 解析格式字符串：修剪后大小写不敏感等于 `json` 时为 JSON，其余为文本。
fn parse_format(format: &str) -> LogFormat {
    if format.trim().eq_ignore_ascii_case("json") {
        LogFormat::Json
    } else {
        LogFormat::Text
    }
}

/// 一条结构化日志的属性值（仅显式列出的标量）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LogValue<'a> {
    /// 字符串（按原样输出/转义，不截断）。
    Str(&'a str),
    /// 有符号整数。
    I64(i64),
    /// 无符号整数。
    U64(u64),
    /// 32 位无符号整数（计数用短写）。
    U32(u32),
    /// 布尔值。
    Bool(bool),
    /// 浮点数；非有限值在 JSON 中输出为 null、文本中输出为 NaN/inf。
    F64(f64),
}

impl<'a> From<&'a str> for LogValue<'a> {
    fn from(value: &'a str) -> Self {
        Self::Str(value)
    }
}

impl From<i64> for LogValue<'_> {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}

impl From<u64> for LogValue<'_> {
    fn from(value: u64) -> Self {
        Self::U64(value)
    }
}

impl From<bool> for LogValue<'_> {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<f64> for LogValue<'_> {
    fn from(value: f64) -> Self {
        Self::F64(value)
    }
}

impl LogValue<'_> {
    /// 转为 JSON 值（非有限浮点为 null）。
    fn to_json(self) -> serde_json::Value {
        match self {
            Self::Str(s) => serde_json::Value::String(s.to_owned()),
            Self::I64(v) => serde_json::Value::Number(v.into()),
            Self::U64(v) => serde_json::Value::Number(v.into()),
            Self::U32(v) => serde_json::Value::Number(v.into()),
            Self::Bool(v) => serde_json::Value::Bool(v),
            Self::F64(v) => serde_json::Number::from_f64(v)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
        }
    }

    /// 文本形式（未加引号的原始表示）。
    fn to_text(self) -> String {
        match self {
            Self::Str(s) => s.to_owned(),
            Self::I64(v) => v.to_string(),
            Self::U64(v) => v.to_string(),
            Self::U32(v) => v.to_string(),
            Self::Bool(v) => v.to_string(),
            Self::F64(v) => {
                if v.is_nan() {
                    "NaN".to_owned()
                } else if v.is_infinite() {
                    if v > 0.0 { "+Inf" } else { "-Inf" }.to_owned()
                } else {
                    v.to_string()
                }
            }
        }
    }
}

/// 显式持有写入器的结构化日志器。
///
/// 低于配置阈值的记录在调用处即被丢弃（返回 Ok 并不写出），与 slog
/// handler 的级别过滤一致。写入错误原样返回，调用方决定如何处理。
pub struct Logger {
    min_level: Level,
    format: LogFormat,
    add_source: bool,
    writer: Mutex<Box<dyn Write + Send>>,
    now_ms: fn() -> i64,
}

impl Logger {
    /// 以系统时钟新建日志器。
    ///
    /// `writer` 的所有权归日志器；`level` 为最低输出级别；
    /// 当 `level == Debug` 时每条记录附加来源文件与行号。
    pub fn new(level: Level, format: LogFormat, writer: impl Write + Send + 'static) -> Self {
        Self::with_clock(level, format, writer, system_now_ms)
    }

    /// 以注入时钟新建日志器（时钟返回 Unix 毫秒，供测试固定时间）。
    pub fn with_clock(
        level: Level,
        format: LogFormat,
        writer: impl Write + Send + 'static,
        now_ms: fn() -> i64,
    ) -> Self {
        Self {
            min_level: level,
            add_source: level == Level::Debug,
            format,
            writer: Mutex::new(Box::new(writer)),
            now_ms,
        }
    }

    /// 该级别的记录是否会输出。
    pub fn enabled(&self, level: Level) -> bool {
        level >= self.min_level
    }

    /// 输出一条记录。
    ///
    /// `attrs` 仅应包含显式允许的元数据（方法、状态码、计数、脱敏后的
    /// 路径等）；函数不读取或脱敏任意文本，调用方负有不传入正文与
    /// 凭据的责任。来源定位为本调用的调用方位置（经 `#[track_caller]`
    /// 穿透便捷方法）。
    ///
    /// # Errors
    ///
    /// 写入器写入或刷新失败、内部锁中毒时返回 io 错误。
    #[track_caller]
    pub fn log(&self, level: Level, msg: &str, attrs: &[(&str, LogValue<'_>)]) -> io::Result<()> {
        if !self.enabled(level) {
            return Ok(());
        }
        let line = self.format_record(level, msg, attrs, Location::caller());
        let mut guard = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("log writer lock poisoned"))?;
        guard.write_all(line.as_bytes())?;
        guard.flush()
    }

    /// 输出 debug 记录（阈值高于 debug 时被丢弃）。
    ///
    /// # Errors
    ///
    /// 写入失败时返回 io 错误。
    #[track_caller]
    pub fn debug(&self, msg: &str, attrs: &[(&str, LogValue<'_>)]) -> io::Result<()> {
        self.log(Level::Debug, msg, attrs)
    }

    /// 输出 info 记录。
    ///
    /// # Errors
    ///
    /// 写入失败时返回 io 错误。
    #[track_caller]
    pub fn info(&self, msg: &str, attrs: &[(&str, LogValue<'_>)]) -> io::Result<()> {
        self.log(Level::Info, msg, attrs)
    }

    /// 输出 warn 记录。
    ///
    /// # Errors
    ///
    /// 写入失败时返回 io 错误。
    #[track_caller]
    pub fn warn(&self, msg: &str, attrs: &[(&str, LogValue<'_>)]) -> io::Result<()> {
        self.log(Level::Warn, msg, attrs)
    }

    /// 输出 error 记录。
    ///
    /// # Errors
    ///
    /// 写入失败时返回 io 错误。
    #[track_caller]
    pub fn error(&self, msg: &str, attrs: &[(&str, LogValue<'_>)]) -> io::Result<()> {
        self.log(Level::Error, msg, attrs)
    }

    /// 格式化单条记录（含末尾换行；低于阈值的记录不会走到这里）。
    fn format_record(
        &self,
        level: Level,
        msg: &str,
        attrs: &[(&str, LogValue<'_>)],
        loc: &Location<'_>,
    ) -> String {
        let time = format_rfc3339_utc((self.now_ms)());
        let mut out = String::new();
        match self.format {
            LogFormat::Json => {
                out.push_str("{\"time\":");
                push_json_str(&mut out, &time);
                out.push_str(",\"level\":");
                push_json_str(&mut out, level.as_str());
                out.push_str(",\"msg\":");
                push_json_str(&mut out, msg);
                if self.add_source {
                    out.push_str(",\"source\":{\"file\":");
                    push_json_str(&mut out, loc.file());
                    out.push_str(",\"line\":");
                    out.push_str(&loc.line().to_string());
                    out.push('}');
                }
                for (key, value) in attrs {
                    if sensitive_field(key) {
                        continue;
                    }
                    out.push(',');
                    push_json_str(&mut out, key);
                    out.push(':');
                    out.push_str(&value.to_json().to_string());
                }
                out.push_str("}\n");
            }
            LogFormat::Text => {
                out.push_str("time=");
                out.push_str(&time);
                out.push_str(" level=");
                out.push_str(level.as_str());
                out.push_str(" msg=");
                out.push_str(&quote_if_needed(msg));
                if self.add_source {
                    out.push_str(" source=");
                    out.push_str(&format!("{}:{}", loc.file(), loc.line()));
                }
                for (key, value) in attrs {
                    if sensitive_field(key) {
                        continue;
                    }
                    out.push(' ');
                    out.push_str(key);
                    out.push('=');
                    out.push_str(&quote_if_needed(&value.to_text()));
                }
                out.push('\n');
            }
        }
        out
    }
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("min_level", &self.min_level)
            .field("format", &self.format)
            .field("add_source", &self.add_source)
            .finish_non_exhaustive()
    }
}

/// 按基线 `Setup` 的选项语义新建日志器并交还持有权。
///
/// `level` 经 [`parse_level`] 解析（未知回退 info）；`format` 修剪后
/// 大小写不敏感等于 `json` 时输出 JSON，其余输出文本。
/// 与 Go 不同，本函数不安装任何进程全局 logger——调用方显式持有
/// 返回值即为全部状态。
pub fn setup(level: &str, format: &str, writer: impl Write + Send + 'static) -> Logger {
    Logger::with_clock(
        parse_level(level),
        parse_format(format),
        writer,
        system_now_ms,
    )
}

/// 同 [`setup`]，但时间来自注入时钟（返回 Unix 毫秒）。
pub fn setup_with_clock(
    level: &str,
    format: &str,
    writer: impl Write + Send + 'static,
    now_ms: fn() -> i64,
) -> Logger {
    Logger::with_clock(parse_level(level), parse_format(format), writer, now_ms)
}

/// 返回路径与查询串，凭据类路由丢弃全部查询（对照 Go `RedactQuery`）。
///
/// 查询为空时只返回路径。以 `/auth/`、`/devices/enroll`、`/admin/ui/`
/// 开头的路径仅返回路径（其参数为回调码、轮询令牌或单次链接）；
/// 其他路径遇到敏感字段或编码后的参数名时也丢弃查询串。其余返回 `path?query`。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::logging::redact_query;
///
/// assert_eq!(redact_query("/auth/github/callback", "code=secret"), "/auth/github/callback");
/// assert_eq!(redact_query("/devices", "kind=phone"), "/devices?kind=phone");
/// ```
pub fn redact_query(path: &str, raw_query: &str) -> String {
    if raw_query.is_empty()
        || raw_query.split('&').any(|part| {
            let key = part.split('=').next().unwrap_or_default();
            key.contains('%') || sensitive_field(key)
        })
    {
        return path.to_owned();
    }
    for prefix in ["/auth/", "/devices/enroll", "/admin/ui/"] {
        if path.starts_with(prefix) {
            return path.to_owned();
        }
    }
    format!("{path}?{raw_query}")
}

// 同一份规则用于日志属性和 URL 参数，避免格式切换后泄露凭据。
fn sensitive_field(key: &str) -> bool {
    [
        "authorization",
        "password",
        "token",
        "access_token",
        "refresh_token",
        "api_key",
        "secret",
        "cookie",
        "body",
        "prompt",
        "private_key",
        "args",
    ]
    .iter()
    .any(|k| key.eq_ignore_ascii_case(k))
}

/// 系统时钟的 Unix 毫秒（1970 年前不可能，负值截断为 0 的域向下取整由格式化处理）。
fn system_now_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_millis()).unwrap_or(i64::MAX),
        Err(e) => {
            let ms = i64::try_from(e.duration().as_millis()).unwrap_or(i64::MAX);
            ms.saturating_neg()
        }
    }
}

/// 追加一个 JSON 字符串字面量（含引号与转义）。
fn push_json_str(out: &mut String, value: &str) {
    out.push_str(&serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned()));
}

/// 需要时为文本值加引号（空串或含空白、`=`、`"`、控制/非 ASCII 字符时）。
fn quote_if_needed(value: &str) -> String {
    let needs = value.is_empty()
        || value
            .bytes()
            .any(|b| b <= b' ' || b == b'=' || b == b'"' || b == 0x7f || b >= 0x80);
    if needs {
        serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
    } else {
        value.to_owned()
    }
}

/// 把 Unix 毫秒格式化为 UTC RFC3339（秒级精度，毫秒部分修剪尾零）。
///
/// 负毫秒（1970 年前）用向下取整的欧几里得除法处理，保证
/// `-1` 毫秒格式化为 `1969-12-31T23:59:59.999`。
pub(crate) fn format_rfc3339_utc(ms: i64) -> String {
    let (days, day_ms) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    let (hour, rem) = (day_ms / 3_600_000, day_ms % 3_600_000);
    let (minute, rem) = (rem / 60_000, rem % 60_000);
    let (second, milli) = (rem / 1_000, rem % 1_000);
    let (year, month, day) = civil_from_days(days);
    let mut out = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    if milli != 0 {
        let mut frac = format!("{milli:03}");
        while frac.ends_with('0') {
            frac.pop();
        }
        out.push('.');
        out.push_str(&frac);
    }
    out.push('Z');
    out
}

/// 天数（1970-01-01 起）转公元三元组（Howard Hinnant 算法，欧几里得除法适配负数）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}
