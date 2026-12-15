//! Bridge/Relay 的 TOML 配置：默认值、加载、环境覆盖、工作区校验与原子保存（P1.3）。
//!
//! 对照 Go 基线 `internal/config/config.go`（go-toml v2）。
//! 加载语义：先取硬编码默认，再以文件字段整体覆盖（未知键忽略），
//! 限额字段 ≤ 0 时回落默认，路径字段按 `~` 展开（仅基线列明的
//! workspaces/state_dir/audit_log/nvim_repo 与配置路径本身）。
//! Relay 额外应用 `RELAY_*` 环境覆盖（非空才生效，布尔仅认 `1`/`true`）。
//!
//! 保存工作区时以通用 TOML 表读入现有文件、仅替换 `workspaces` 一项
//! 并重写：未知字段、嵌套表与思考等级等都保留（注释与排版不保留，
//! 与基线用 map 重写的行为相同）。新内容落临时文件（0600）同步后
//! 原子重命名，目标文件权限 0600、新建目录权限 0700；既有文件解析
//! 失败时拒绝改写且原样保留。
//!
//! 一切错误经 [`crate::config::ConfigError`] 返回；其展示不包含任何配置值（尤其是
//! Relay 密钥），底层来源保留在 `source()` 链上供边界转换。

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// 桥接默认屏幕空闲毫秒（基线 `DefaultScreenIdleMs`）。
pub const DEFAULT_SCREEN_IDLE_MS: i64 = 120;
/// 桥接默认 mux 转储行数（基线 `DefaultMuxDumpLines`）。
pub const DEFAULT_MUX_DUMP_LINES: i64 = 2000;
/// 桥接默认最大输入字节（基线 `DefaultMaxInputBytes`）。
pub const DEFAULT_MAX_INPUT_BYTES: i64 = 65_536;

/// 配置存取失败的类别。
#[derive(Debug)]
pub enum ConfigError {
    /// 底层文件系统错误（保留来源；展示为系统错误文案，不含路径值）。
    Io(io::Error),
    /// TOML 解析/编码失败（保留来源；展示仅含配置类别名，不泄露值）。
    Parse(&'static str, Box<dyn Error + Send + Sync>),
    /// 静态校验说明（如空路径、无家目录、cwd 不在工作区等）。
    Invalid(&'static str),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(source) => fmt::Display::fmt(source, f),
            Self::Parse(context, _) => write!(f, "parse {context} config"),
            Self::Invalid(reason) => f.write_str(reason),
        }
    }
}

impl Error for ConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::Parse(_, source) => Some(source.as_ref()),
            Self::Invalid(_) => None,
        }
    }
}

impl From<io::Error> for ConfigError {
    fn from(source: io::Error) -> Self {
        Self::Io(source)
    }
}

/// 构造解析错误（上下文为静态类别名，避免把值写进展示文案）。
fn parse_err(context: &'static str, source: Box<dyn Error + Send + Sync>) -> ConfigError {
    ConfigError::Parse(context, source)
}

/// 把字段类型错误改标为指定配置类别（字段名仅为静态说明，不含值）。
fn with_context(err: ConfigError, context: &'static str) -> ConfigError {
    match err {
        ConfigError::Parse(_, source) => ConfigError::Parse(context, source),
        other => other,
    }
}

/// 拼装字段类型错误的来源文本（仅静态说明，不含输入值）。
fn type_err(field: &'static str) -> ConfigError {
    parse_err(
        "bridge",
        Box::new(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("field `{field}` has unexpected type"),
        )),
    )
}

/// 本地桥接守护进程的配置（`sidekick-bridge/config.toml`）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BridgeConfig {
    /// 中继地址（`relay_url`），不做 `~` 展开。
    pub relay_url: String,
    /// 允许的工作区目录（`workspaces`），加载时逐项展开 `~`。
    pub workspaces: Vec<String>,
    /// 允许的工具名单（`tools`）。
    pub tools: Vec<String>,
    /// 状态目录（`state_dir`），加载时展开 `~`。
    pub state_dir: String,
    /// 审计日志路径（`audit_log`），加载时展开 `~`。
    pub audit_log: String,
    /// Neovim 仓库路径（`nvim_repo`），加载时展开 `~`。
    pub nvim_repo: String,
    /// tmux socket 名（`tmux_socket`），不做 `~` 展开。
    pub tmux_socket: String,
    /// 屏幕空闲阈值毫秒（`screen_idle_ms`），≤ 0 时回落默认。
    pub screen_idle_ms: i64,
    /// mux 转储行数（`mux_dump_lines`），≤ 0 时回落默认。
    pub mux_dump_lines: i64,
    /// 最大单次输入字节（`max_input_bytes`），≤ 0 时回落默认。
    pub max_input_bytes: i64,
    /// 日志级别字符串（`log_level`）。
    pub log_level: String,
    /// 日志格式字符串（`log_format`，`text` 或 `json`）。
    pub log_format: String,
    /// 新会话默认运行时模式（`default_runtime_mode`）。
    pub default_runtime_mode: String,
    /// 按工具覆盖的运行时模式（`tool_runtime_modes` 表）。
    pub tool_runtime_modes: BTreeMap<String, String>,
    /// 新原生会话默认思考等级；空表示读 Agent 自身配置。
    /// 未知等级名原样保留，由运行时层丢弃（基线 `thinking_test` 约定）。
    pub default_thinking_level: String,
    /// 按工具覆盖的思考等级（`tool_thinking_levels` 表），未知值原样保留。
    pub tool_thinking_levels: BTreeMap<String, String>,
}

/// 公共中继服务的配置（`sidekick-relay` 的 TOML，可再由 `RELAY_*` 覆盖）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RelayConfig {
    /// 监听地址（`listen`），形如 `host:port`。
    pub listen: String,
    /// 对外公开 URL（`public_url`）。
    pub public_url: String,
    /// GitHub OAuth 客户端 ID（`gh_client_id`）；错误信息中不得回显其值。
    pub gh_client_id: String,
    /// GitHub OAuth 客户端密钥（`gh_client_secret`）；错误信息中不得回显其值。
    pub gh_client_secret: String,
    /// 允许登录的 GitHub 账号（`gh_allowed_logins`）。
    pub gh_allowed_logins: Vec<String>,
    /// 管理员账号（`admin_logins`）。
    pub admin_logins: Vec<String>,
    /// 是否强制 TOTP（`require_totp`）。
    pub require_totp: bool,
    /// 访问令牌时长字符串（`access_ttl`，Go 时长格式）。
    pub access_ttl: String,
    /// 刷新令牌时长字符串（`refresh_ttl`，Go 时长格式）。
    pub refresh_ttl: String,
    /// 数据库路径（`db_path`）。
    pub db_path: String,
    /// JWT 签名密钥路径（`jwt_key_path`）。
    pub jwt_key_path: String,
    /// 开发免登录开关（`dev_login`）；仅回环客户端被采纳（逻辑在后续阶段）。
    pub dev_login: bool,
    /// 日志级别字符串（`log_level`）。
    pub log_level: String,
    /// 日志格式字符串（`log_format`）。
    pub log_format: String,
}

/// 桥接默认配置（基线 `DefaultBridgeConfig`）。
pub fn default_bridge_config() -> BridgeConfig {
    BridgeConfig {
        tools: [
            "codex",
            "claude",
            "pi",
            "omp",
            "devin",
            "antigravity",
            "grok",
            "opencode",
        ]
        .iter()
        .map(ToString::to_string)
        .collect(),
        audit_log: "~/.local/state/sidekick-bridge/audit.jsonl".to_owned(),
        screen_idle_ms: DEFAULT_SCREEN_IDLE_MS,
        mux_dump_lines: DEFAULT_MUX_DUMP_LINES,
        max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
        log_level: "info".to_owned(),
        log_format: "text".to_owned(),
        ..BridgeConfig::default()
    }
}

/// Relay 默认配置（基线 `DefaultRelayConfig`）。
pub fn default_relay_config() -> RelayConfig {
    RelayConfig {
        listen: "0.0.0.0:8080".to_owned(),
        public_url: "http://localhost:8080".to_owned(),
        require_totp: true,
        access_ttl: "15m".to_owned(),
        refresh_ttl: "720h".to_owned(),
        db_path: "relay.db".to_owned(),
        jwt_key_path: "jwt-ed25519.pem".to_owned(),
        log_level: "info".to_owned(),
        log_format: "text".to_owned(),
        ..RelayConfig::default()
    }
}

/// 展开路径首部的 `~` 或 `~/` 为 `home`（`go filepath.Join(home, rest)` 语义）。
///
/// `home` 为空且需要展开时返回 [`ConfigError::Invalid`]；`~user` 不展开。
///
/// # Errors
///
/// 需要展开但 `home` 为空时返回 [`ConfigError::Invalid`]。
pub fn expand_home(path: &str, home: &str) -> Result<String, ConfigError> {
    if path == "~" || path.starts_with("~/") {
        if home.is_empty() {
            return Err(ConfigError::Invalid(
                "home directory unavailable for ~ expansion",
            ));
        }
        return Ok(crate::join_clean(&[home, &path[1..]]));
    }
    Ok(path.to_owned())
}

/// 从 TOML 表取字符串字段（类型错误记为解析错误，不回显值）。
fn table_string(table: &toml::Table, key: &str) -> Result<Option<String>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(type_err(match key {
            "gh_client_secret" | "gh_client_id" => "relay credential",
            _ => "bridge",
        })),
    }
}

/// 从 TOML 表取整数（i64）字段。
fn table_int(table: &toml::Table, key: &str) -> Result<Option<i64>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::Integer(i)) => Ok(Some(*i)),
        Some(_) => Err(parse_err(
            "bridge",
            Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "integer field has unexpected type",
            )),
        )),
    }
}

/// 从 TOML 表取布尔字段。
fn table_bool(table: &toml::Table, key: &str) -> Result<Option<bool>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::Boolean(b)) => Ok(Some(*b)),
        Some(_) => Err(parse_err(
            "relay",
            Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "boolean field has unexpected type",
            )),
        )),
    }
}

/// 从 TOML 表取字符串数组字段（元素非字符串即拒绝）。
fn table_string_vec(table: &toml::Table, key: &str) -> Result<Option<Vec<String>>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    toml::Value::String(s) => out.push(s.clone()),
                    _ => {
                        return Err(parse_err(
                            "bridge",
                            Box::new(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "array field has non-string element",
                            )),
                        ));
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(parse_err(
            "bridge",
            Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "array field has unexpected type",
            )),
        )),
    }
}

/// 从 TOML 表取字符串到字符串的映射表字段。
fn table_string_map(
    table: &toml::Table,
    key: &str,
) -> Result<Option<BTreeMap<String, String>>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(toml::Value::Table(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                match v {
                    toml::Value::String(s) => {
                        out.insert(k.clone(), s.clone());
                    }
                    _ => {
                        return Err(parse_err(
                            "bridge",
                            Box::new(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "table field has non-string value",
                            )),
                        ));
                    }
                }
            }
            Ok(Some(out))
        }
        Some(_) => Err(parse_err(
            "bridge",
            Box::new(io::Error::new(
                io::ErrorKind::InvalidData,
                "table field has unexpected type",
            )),
        )),
    }
}

/// 应用桥接 TOML 表到目标（字段出现即整体覆盖，未知键忽略）。
fn apply_bridge_table(cfg: &mut BridgeConfig, table: &toml::Table) -> Result<(), ConfigError> {
    if let Some(v) = table_string(table, "relay_url")? {
        cfg.relay_url = v;
    }
    if let Some(v) = table_string_vec(table, "workspaces")? {
        cfg.workspaces = v;
    }
    if let Some(v) = table_string_vec(table, "tools")? {
        cfg.tools = v;
    }
    if let Some(v) = table_string(table, "state_dir")? {
        cfg.state_dir = v;
    }
    if let Some(v) = table_string(table, "audit_log")? {
        cfg.audit_log = v;
    }
    if let Some(v) = table_string(table, "nvim_repo")? {
        cfg.nvim_repo = v;
    }
    if let Some(v) = table_string(table, "tmux_socket")? {
        cfg.tmux_socket = v;
    }
    if let Some(v) = table_int(table, "screen_idle_ms")? {
        cfg.screen_idle_ms = v;
    }
    if let Some(v) = table_int(table, "mux_dump_lines")? {
        cfg.mux_dump_lines = v;
    }
    if let Some(v) = table_int(table, "max_input_bytes")? {
        cfg.max_input_bytes = v;
    }
    if let Some(v) = table_string(table, "log_level")? {
        cfg.log_level = v;
    }
    if let Some(v) = table_string(table, "log_format")? {
        cfg.log_format = v;
    }
    if let Some(v) = table_string(table, "default_runtime_mode")? {
        cfg.default_runtime_mode = v;
    }
    if let Some(v) = table_string_map(table, "tool_runtime_modes")? {
        cfg.tool_runtime_modes = v;
    }
    if let Some(v) = table_string(table, "default_thinking_level")? {
        cfg.default_thinking_level = v;
    }
    if let Some(v) = table_string_map(table, "tool_thinking_levels")? {
        cfg.tool_thinking_levels = v;
    }
    Ok(())
}

/// 应用 Relay TOML 表到目标（密钥等字段只在成功后赋值，错误不回显值）。
fn apply_relay_table(cfg: &mut RelayConfig, table: &toml::Table) -> Result<(), ConfigError> {
    // 先逐项校验、收集，再一次性赋值，避免半成品外泄到调用方不可见（错误路径不产出配置）。
    let listen = table_string(table, "listen")?;
    let public_url = table_string(table, "public_url")?;
    let gh_client_id = table_string(table, "gh_client_id")?;
    let gh_client_secret = table_string(table, "gh_client_secret")?;
    let gh_allowed = table_string_vec(table, "gh_allowed_logins")?;
    let admins = table_string_vec(table, "admin_logins")?;
    let require_totp = table_bool(table, "require_totp")?;
    let access_ttl = table_string(table, "access_ttl")?;
    let refresh_ttl = table_string(table, "refresh_ttl")?;
    let db_path = table_string(table, "db_path")?;
    let jwt_key_path = table_string(table, "jwt_key_path")?;
    let dev_login = table_bool(table, "dev_login")?;
    let log_level = table_string(table, "log_level")?;
    let log_format = table_string(table, "log_format")?;
    if let Some(v) = listen {
        cfg.listen = v;
    }
    if let Some(v) = public_url {
        cfg.public_url = v;
    }
    if let Some(v) = gh_client_id {
        cfg.gh_client_id = v;
    }
    if let Some(v) = gh_client_secret {
        cfg.gh_client_secret = v;
    }
    if let Some(v) = gh_allowed {
        cfg.gh_allowed_logins = v;
    }
    if let Some(v) = admins {
        cfg.admin_logins = v;
    }
    if let Some(v) = require_totp {
        cfg.require_totp = v;
    }
    if let Some(v) = access_ttl {
        cfg.access_ttl = v;
    }
    if let Some(v) = refresh_ttl {
        cfg.refresh_ttl = v;
    }
    if let Some(v) = db_path {
        cfg.db_path = v;
    }
    if let Some(v) = jwt_key_path {
        cfg.jwt_key_path = v;
    }
    if let Some(v) = dev_login {
        cfg.dev_login = v;
    }
    if let Some(v) = log_level {
        cfg.log_level = v;
    }
    if let Some(v) = log_format {
        cfg.log_format = v;
    }
    Ok(())
}

/// 加载桥接配置：以默认值为底，文件不存在或路径为空时仅返回默认值。
///
/// 路径与列明的路径字段先以 `home` 展开 `~`；限额 ≤ 0 回落默认。
/// 文件内容非 UTF-8、TOML 语法错误或字段类型错误时返回解析错误，
/// 其展示不包含文件中的任何值。
///
/// # Errors
///
/// 展开失败（见 [`expand_home`]）、非不存在类读错误、解析错误时返回对应类别。
pub fn load_bridge_with_home(path: Option<&Path>, home: &str) -> Result<BridgeConfig, ConfigError> {
    let mut cfg = default_bridge_config();
    if let Some(path) = path {
        let expanded = expand_home(&path.to_string_lossy(), home)?;
        match std::fs::read(&expanded) {
            Ok(bytes) => {
                let text =
                    String::from_utf8(bytes).map_err(|e| parse_err("bridge", Box::new(e)))?;
                let table: toml::Table =
                    toml::from_str(&text).map_err(|e| parse_err("bridge", Box::new(e)))?;
                apply_bridge_table(&mut cfg, &table)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(ConfigError::Io(e)),
        }
    }
    if cfg.screen_idle_ms <= 0 {
        cfg.screen_idle_ms = DEFAULT_SCREEN_IDLE_MS;
    }
    if cfg.mux_dump_lines <= 0 {
        cfg.mux_dump_lines = DEFAULT_MUX_DUMP_LINES;
    }
    if cfg.max_input_bytes <= 0 {
        cfg.max_input_bytes = DEFAULT_MAX_INPUT_BYTES;
    }
    for ws in &mut cfg.workspaces {
        *ws = expand_home(ws, home)?;
    }
    if !cfg.state_dir.is_empty() {
        cfg.state_dir = expand_home(&cfg.state_dir, home)?;
    }
    if !cfg.audit_log.is_empty() {
        cfg.audit_log = expand_home(&cfg.audit_log, home)?;
    }
    if !cfg.nvim_repo.is_empty() {
        cfg.nvim_repo = expand_home(&cfg.nvim_repo, home)?;
    }
    Ok(cfg)
}

/// 以真实 `$HOME` 加载桥接配置（[`load_bridge_with_home`] 的环境版）。
///
/// # Errors
///
/// 展开失败、读错误或解析错误时返回对应类别。
pub fn load_bridge(path: Option<&Path>) -> Result<BridgeConfig, ConfigError> {
    load_bridge_with_home(path, &crate::home_from_env())
}

/// 加载 Relay 配置并应用 `RELAY_*` 环境覆盖（见 [`load_relay_with_env`]，以真实环境读取）。
///
/// # Errors
///
/// 非不存在类读错误或解析错误时返回对应类别。
pub fn load_relay(path: Option<&Path>) -> Result<RelayConfig, ConfigError> {
    load_relay_with_env(path, &|key| {
        let v = crate::env_str(key);
        if v.is_empty() { None } else { Some(v) }
    })
}

/// 加载 Relay 配置，环境变量经 `env` 注入（返回非空值才算设置）。
///
/// 文件不存在或路径为空时以默认值打底。覆盖规则（与基线逐项一致）：
/// `RELAY_GH_CLIENT_ID`、`RELAY_GH_CLIENT_SECRET`、`RELAY_JWT_KEY_PATH`、
/// `RELAY_DB_PATH`、`RELAY_LOG_LEVEL`、`RELAY_LOG_FORMAT` 非空时替换；
/// `RELAY_REQUIRE_TOTP`、`RELAY_DEV_LOGIN` 非空时取「值为 `1` 或大小写
/// 不敏感的 `true`」，其余一切非空值均为 false（可覆盖默认 true）。
///
/// # Errors
///
/// 非不存在类读错误或解析错误时返回对应类别（展示不含配置值）。
pub fn load_relay_with_env(
    path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<RelayConfig, ConfigError> {
    let mut cfg = default_relay_config();
    if let Some(path) = path {
        match std::fs::read(path) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).map_err(|e| parse_err("relay", Box::new(e)))?;
                let table: toml::Table =
                    toml::from_str(&text).map_err(|e| parse_err("relay", Box::new(e)))?;
                apply_relay_table(&mut cfg, &table).map_err(|e| with_context(e, "relay"))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(ConfigError::Io(e)),
        }
    }
    if let Some(v) = env("RELAY_GH_CLIENT_ID")
        && !v.is_empty()
    {
        cfg.gh_client_id = v;
    }
    if let Some(v) = env("RELAY_GH_CLIENT_SECRET")
        && !v.is_empty()
    {
        cfg.gh_client_secret = v;
    }
    if let Some(v) = env("RELAY_JWT_KEY_PATH")
        && !v.is_empty()
    {
        cfg.jwt_key_path = v;
    }
    if let Some(v) = env("RELAY_DB_PATH")
        && !v.is_empty()
    {
        cfg.db_path = v;
    }
    if let Some(v) = env("RELAY_REQUIRE_TOTP")
        && !v.is_empty()
    {
        cfg.require_totp = v == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Some(v) = env("RELAY_DEV_LOGIN")
        && !v.is_empty()
    {
        cfg.dev_login = v == "1" || v.eq_ignore_ascii_case("true");
    }
    if let Some(v) = env("RELAY_LOG_LEVEL")
        && !v.is_empty()
    {
        cfg.log_level = v;
    }
    if let Some(v) = env("RELAY_LOG_FORMAT")
        && !v.is_empty()
    {
        cfg.log_format = v;
    }
    Ok(cfg)
}

/// 原子更新配置文件中的 `workspaces` 一项并保留其余全部字段。
///
/// 路径经 `home` 展开 `~`；工作区列表逐项修剪空白（空项丢弃）、展开
/// `~`、词法清理并保序去重。既有文件不存在或仅空白时以仅含
/// `workspaces` 的表起笔；既有内容解析失败时拒绝改写并原样保留。
/// 编码后写入同目录临时文件 `600`、同步，再重命名覆盖；新建父目录
/// 权限 0700。注释与原排版不保留（与基线 map 重写相同）。
///
/// # Errors
///
/// 空路径、展开失败、既有文件解析/编码失败、建目录/写临时文件/重命名
/// 失败时返回对应类别。
pub fn save_bridge_workspaces_with_home(
    path: &Path,
    workspaces: &[String],
    home: &str,
) -> Result<(), ConfigError> {
    if path.to_string_lossy().trim().is_empty() {
        return Err(ConfigError::Invalid("empty config path"));
    }
    let expanded = expand_home(&path.to_string_lossy(), home)?;
    let expanded_path = PathBuf::from(&expanded);

    let mut cleaned: Vec<String> = Vec::new();
    for ws in workspaces {
        let trimmed = ws.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded_ws = expand_home(trimmed, home)?;
        let cleaned_ws = crate::clean_path(&expanded_ws);
        if !cleaned.contains(&cleaned_ws) {
            cleaned.push(cleaned_ws);
        }
    }

    let mut doc: toml::Table = toml::Table::new();
    match std::fs::read(&expanded_path) {
        Ok(bytes) => {
            let text = String::from_utf8(bytes).map_err(|e| parse_err("bridge", Box::new(e)))?;
            if !text.trim().is_empty() {
                doc = toml::from_str(&text).map_err(|e| parse_err("bridge", Box::new(e)))?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(ConfigError::Io(e)),
    }
    doc.insert(
        "workspaces".to_owned(),
        toml::Value::Array(cleaned.into_iter().map(toml::Value::String).collect()),
    );
    let encoded = toml::to_string(&doc).map_err(|e| parse_err("bridge", Box::new(e)))?;

    let dir = expanded_path
        .parent()
        .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf);
    let dir_for_create = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        &dir
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir_for_create)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir_for_create).map_err(ConfigError::Io)?;
    }

    crate::atomic::replace(&expanded_path, encoded.as_bytes())?;
    Ok(())
}

/// 以真实 `$HOME` 原子更新工作区列表（见 [`save_bridge_workspaces_with_home`]）。
///
/// # Errors
///
/// 见注入版的错误分类。
pub fn save_bridge_workspaces(path: &Path, workspaces: &[String]) -> Result<(), ConfigError> {
    save_bridge_workspaces_with_home(path, workspaces, &crate::home_from_env())
}

impl BridgeConfig {
    /// 工具名是否在允许名单中（空名恒为否，与基线一致）。
    pub fn validate_tool(&self, tool: &str) -> bool {
        !tool.is_empty() && self.tools.iter().any(|t| t == tool)
    }

    /// 解析 cwd 的符号链接后，检查其是否在任一允许工作区目录之内。
    ///
    /// `cwd` 先以 `home` 展开 `~`，再规范化（解析全部符号链接）且必须为
    /// 已存在的目录；工作区目录规范化失败时跳过该项。返回规范化后的
    /// cwd 路径。经软链逃逸到工作区外者与不在任何工作区内者均拒绝。
    ///
    /// # Errors
    ///
    /// cwd 为空、未配置任何工作区、展开/cwd 规范化失败、cwd 不是目录、
    /// 或不在工作区内时返回 [`ConfigError::Invalid`]（规范化 io 细节保留来源需
    /// 另行取用，本函数的拒绝不回显用户给定的路径）。
    pub fn validate_workspace(&self, cwd: &str, home: &str) -> Result<PathBuf, ConfigError> {
        validate_workspace_in(&self.workspaces, cwd, home)
    }
}

/// 按给定工作区列表校验 cwd（运行时可增删工作区，见 `AddWorkspace`）。
///
/// # Errors
/// 空 cwd、无工作区、规范化失败、不是目录或不在工作区内时返回错误。
pub fn validate_workspace_in(
    workspaces: &[String],
    cwd: &str,
    home: &str,
) -> Result<PathBuf, ConfigError> {
    if cwd.is_empty() {
        return Err(ConfigError::Invalid("empty cwd"));
    }
    if workspaces.is_empty() {
        return Err(ConfigError::Invalid("no workspaces configured"));
    }
    let expanded = expand_home(cwd, home)?;
    let resolved = std::fs::canonicalize(&expanded)
        .map_err(|_| ConfigError::Invalid("cwd cannot be resolved"))?;
    if !resolved.is_dir() {
        return Err(ConfigError::Invalid("cwd is not an existing directory"));
    }
    for ws in workspaces {
        let Ok(ws_resolved) = std::fs::canonicalize(ws) else {
            continue;
        };
        if resolved.starts_with(&ws_resolved) {
            return Ok(resolved);
        }
    }
    Err(ConfigError::Invalid("cwd is outside configured workspaces"))
}

impl RelayConfig {
    /// 访问令牌时长（纳秒）；`access_ttl` 为空时回默认 15 分钟（基线 `AccessDuration`）。
    ///
    /// # Errors
    ///
    /// 时长字符串不合法时返回 [`ConfigError::Invalid`]。
    pub fn access_duration_ns(&self) -> Result<i64, ConfigError> {
        if self.access_ttl.is_empty() {
            return Ok(15 * 60 * 1_000_000_000);
        }
        parse_go_duration_ns(&self.access_ttl)
    }

    /// 刷新令牌时长（纳秒）；`refresh_ttl` 为空时回默认 720 小时（基线 `RefreshDuration`）。
    ///
    /// # Errors
    ///
    /// 时长字符串不合法时返回 [`ConfigError::Invalid`]。
    pub fn refresh_duration_ns(&self) -> Result<i64, ConfigError> {
        if self.refresh_ttl.is_empty() {
            return Ok(720 * 3_600_000_000_000);
        }
        parse_go_duration_ns(&self.refresh_ttl)
    }
}

/// 解析 Go `time.ParseDuration` 形式为纳秒（有符号 i64，最大约 292 年）。
///
/// 语法：可选正负号后跟一至多个 `<十进制数>[.<小数>]<单位>` 片段，
/// 单位为 `ns`、`us`（含 `µs`/`μs`）、`ms`、`s`、`m`、`h`；
/// 唯独 `0`（可带符号）允许无单位。其余情形（空串、纯单位、无单位非零、
/// 未知单位、溢出）返回 [`ConfigError::Invalid`]。
///
/// # Errors
///
/// 语法不合法或数值溢出 i64 纳秒时返回 `Invalid`。
///
/// # Examples
///
/// ```rust
/// use sidekick_core::config::parse_go_duration_ns;
///
/// assert_eq!(parse_go_duration_ns("1h30m").expect("复合时长"), 5_400_000_000_000);
/// assert_eq!(parse_go_duration_ns("0").expect("零"), 0);
/// assert!(parse_go_duration_ns("10").is_err());
/// ```
pub fn parse_go_duration_ns(s: &str) -> Result<i64, ConfigError> {
    let invalid = || ConfigError::Invalid("invalid duration");
    if s.is_empty() {
        return Err(invalid());
    }
    let (negative, rest) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    if rest.is_empty() {
        return Err(invalid());
    }
    if rest == "0" {
        return Ok(0);
    }
    let bytes = rest.as_bytes();
    let mut idx = 0usize;
    let mut total: i128 = 0;
    while idx < bytes.len() {
        // 小数点前后合计至少一位数字，允许 .5s 和 1.s。
        let start = idx;
        let mut value: i128 = 0;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            value = value
                .checked_mul(10)
                .and_then(|v| v.checked_add(i128::from(bytes[idx] - b'0')))
                .ok_or_else(invalid)?;
            idx += 1;
        }
        let has_integer = idx != start;
        let int_part = value;
        let mut frac_ns: i128 = 0;
        let mut scale: i128 = 1;
        if bytes.get(idx) == Some(&b'.') {
            idx += 1;

            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                if scale <= 1_000_000_000_000_000_000 {
                    frac_ns = frac_ns * 10 + i128::from(bytes[idx] - b'0');
                    scale *= 10;
                }
                idx += 1;
            }
        }
        if !has_integer && scale == 1 {
            return Err(invalid());
        }
        // 单位：最长匹配（µs 为多字节，先取 ASCII 段再处理微符号）。
        let (unit_ns, consumed): (i128, usize) = if rest[idx..].starts_with("ns") {
            (1, 2)
        } else if rest[idx..].starts_with("us") {
            (1_000, 2)
        } else if rest[idx..].starts_with("µs") || rest[idx..].starts_with("μs") {
            (1_000, "µs".len())
        } else if rest[idx..].starts_with("ms") {
            (1_000_000, 2)
        } else if bytes.get(idx) == Some(&b's') {
            (1_000_000_000, 1)
        } else if bytes.get(idx) == Some(&b'm') {
            (60 * 1_000_000_000, 1)
        } else if bytes.get(idx) == Some(&b'h') {
            (3_600 * 1_000_000_000, 1)
        } else {
            return Err(invalid());
        };
        idx += consumed;
        let segment = int_part
            .checked_mul(unit_ns)
            .and_then(|v| {
                if scale > 1 {
                    // 小数部分：frac_ns/scale * unit_ns（向下截断，与 Go 的逐位累加近似一致）。
                    v.checked_add(frac_ns * unit_ns / scale)
                } else {
                    Some(v)
                }
            })
            .ok_or_else(invalid)?;
        total = total.checked_add(segment).ok_or_else(invalid)?;
    }
    i64::try_from(if negative { -total } else { total }).map_err(|_| invalid())
}

/// 默认桥接配置文件路径：`$XDG_CONFIG_HOME/sidekick-bridge/config.toml`，
/// 否则 `~/.config/sidekick-bridge/config.toml`。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_config_path() -> Result<PathBuf, ConfigError> {
    default_bridge_config_path_with(&crate::env_str("XDG_CONFIG_HOME"), &crate::home_from_env())
}

/// [`default_bridge_config_path`] 的注入版本。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_config_path_with(
    xdg_config_home: &str,
    home: &str,
) -> Result<PathBuf, ConfigError> {
    let base = xdg_base(xdg_config_home, home, ".config")?;
    Ok(PathBuf::from(crate::join_clean(&[
        &base,
        "sidekick-bridge",
        "config.toml",
    ])))
}

/// 默认桥接数据目录：`$XDG_DATA_HOME/sidekick-bridge`，否则 `~/.local/share/sidekick-bridge`。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_data_dir() -> Result<PathBuf, ConfigError> {
    default_bridge_data_dir_with(&crate::env_str("XDG_DATA_HOME"), &crate::home_from_env())
}

/// [`default_bridge_data_dir`] 的注入版本。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_data_dir_with(
    xdg_data_home: &str,
    home: &str,
) -> Result<PathBuf, ConfigError> {
    let base = xdg_base(xdg_data_home, home, ".local/share")?;
    Ok(PathBuf::from(crate::join_clean(&[
        &base,
        "sidekick-bridge",
    ])))
}

/// 默认桥接配置目录：`$XDG_CONFIG_HOME/sidekick-bridge`，否则 `~/.config/sidekick-bridge`。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_config_dir() -> Result<PathBuf, ConfigError> {
    default_bridge_config_dir_with(&crate::env_str("XDG_CONFIG_HOME"), &crate::home_from_env())
}

/// [`default_bridge_config_dir`] 的注入版本。
///
/// # Errors
///
/// XDG 与 home 均为空时返回 [`ConfigError::Invalid`]。
pub fn default_bridge_config_dir_with(
    xdg_config_home: &str,
    home: &str,
) -> Result<PathBuf, ConfigError> {
    let base = xdg_base(xdg_config_home, home, ".config")?;
    Ok(PathBuf::from(crate::join_clean(&[
        &base,
        "sidekick-bridge",
    ])))
}

/// 桥接 socket 路径：优先 `$XDG_RUNTIME_DIR/sidekick-bridge.sock`，
/// 否则系统临时目录下的 `sidekick-bridge-<uid>.sock`。
pub fn default_bridge_socket_path() -> PathBuf {
    default_bridge_socket_path_with(
        &crate::env_str("XDG_RUNTIME_DIR"),
        &std::env::temp_dir().to_string_lossy(),
        crate::current_uid(),
    )
}

/// [`default_bridge_socket_path`] 的注入版本。
pub fn default_bridge_socket_path_with(runtime_dir: &str, temp_dir: &str, uid: u32) -> PathBuf {
    if !runtime_dir.is_empty() {
        return PathBuf::from(crate::join_clean(&[runtime_dir, "sidekick-bridge.sock"]));
    }
    PathBuf::from(crate::join_clean(&[
        temp_dir,
        &format!("sidekick-bridge-{uid}.sock"),
    ]))
}

/// XDG 基目录解析：显式值优先，否则 `home/<fallback>`，两者皆空时报错。
fn xdg_base(xdg: &str, home: &str, fallback_suffix: &str) -> Result<String, ConfigError> {
    if !xdg.is_empty() {
        return Ok(xdg.to_owned());
    }
    if !home.is_empty() {
        return Ok(crate::join_clean(&[home, fallback_suffix]));
    }
    Err(ConfigError::Invalid("home directory unavailable"))
}
