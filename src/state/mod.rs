//! sidekick.nvim 持久化会话状态的探测、解析与原子保存（P1.3）。
//!
//! 对照 Go 基线 `internal/state/state.go`。状态目录中每个键对应一个
//! `<key>.json` 文件（键为 SID），写入方是 Neovim 插件的
//! `Util.set_state`（临时文件重命名 + `.bak` 备份）。本模块的边界：
//!
//! - [`crate::state::list`] / [`crate::state::read`] 只做有界读取与逐项校验：非 `.json`、解析失败、
//!   工具/目录为空、键与内容生成的 SID 不一致、会话 id 空白的文件静默
//!   跳过（不报错、不猜测）。同目录多个实例以键精确匹配，绝不按最新
//!   记录回退绑定。
//! - [`crate::state::save`] 先校验键与身份一致，尽力原子备份旧版本为 `.bak`（0600）。
//!   新内容写入同目录临时文件（0600），同步后原子
//!   重命名；任何失败都尽量清理临时文件且原文件保持可读。
//! - [`crate::state::list_nvim_servers`] 合并注册表与运行时目录中的存活 socket，
//!   过滤死 PID 与不存在的路径。
//!
//! SID 的生成注入来自真实环境（`$HOME` 与进程当前目录），与 Go 基线的
//! `os.UserHomeDir` / `filepath.Abs` 语义对应；存量文件的 cwd 多为
//! 绝对路径，其校验不依赖本机目录而只依赖词法规整。

use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

use crate::sid::{GenerateSidError, generate_sid};

/// 原生 hook 事件日志的活动分类（见子模块 `events`）。
pub mod events;

/// 单个状态文件可读取的最大字节数（超出按损坏跳过，防无界读入）。
const MAX_STATE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// 一条持久化会话记录。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    /// 文件名键（SID），不含 `.json` 后缀。
    pub key: String,
    /// 工具名（如 `codex`），非空。
    pub tool: String,
    /// 会话工作目录，非空。
    pub cwd: String,
    /// 可选实例号（8 位十六进制），无实例时为空串。
    pub instance_id: String,
    /// 展示标题，可空。
    pub title: String,
    /// 供应商原生会话信息；旧格式的裸字符串在解析期即被拒绝。
    pub conversation: Option<Conversation>,
    /// 分叉来源信息。
    pub forked_from: Option<ForkInfo>,
    /// 运行时进程 pid；未记录时为 0（保存时省略）。
    pub runtime_pid: i64,
    /// 文件修改时间；无法读取元数据时为 None。列表按此时由新到旧排序。
    pub mod_time: Option<SystemTime>,
}

/// 供应商原生会话元数据（`conversation` 对象）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Conversation {
    /// 原生会话标识（非空白才视为有效会话）。
    pub id: String,
    /// 供应商名（保存时为空则回填为记录的工具名）。
    pub provider: String,
    /// 是否可恢复。
    pub resumable: bool,
    /// 任意原生数据对象；缺失/null 时为空映射，保存的空映射写为 `null`。
    pub data: Map<String, Value>,
}

/// 会话分叉来源（`forked_from` 对象）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkInfo {
    /// 来源供应商。
    pub provider: String,
    /// 来源会话标识。
    pub id: String,
    /// 来源标题。
    pub title: String,
}

/// 状态存取失败的类别。展示文案不包含路径、键或文件内容。
#[derive(Debug)]
pub enum StateError {
    /// 记录必填项或键形态不合法（静态说明）。
    Invalid(&'static str),
    /// 键与（工具， 工作目录， 实例号）生成的 SID 不一致。
    KeyMismatch,
    /// 需要 home 目录但无法确定（无 `$HOME` 且无 XDG）。
    NoHome,
    /// SID 生成失败（保留来源）。
    Sid(GenerateSidError),
    /// 底层文件系统错误（保留来源）。
    Io(io::Error),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "state: {reason}"),
            Self::KeyMismatch => f.write_str("state: key does not match session identity"),
            Self::NoHome => f.write_str("state: home directory unavailable"),
            Self::Sid(source) => fmt::Display::fmt(source, f),
            Self::Io(source) => fmt::Display::fmt(source, f),
        }
    }
}

impl Error for StateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sid(source) => Some(source),
            Self::Io(source) => Some(source),
            Self::Invalid(_) | Self::KeyMismatch | Self::NoHome => None,
        }
    }
}

impl From<io::Error> for StateError {
    fn from(source: io::Error) -> Self {
        Self::Io(source)
    }
}

impl From<GenerateSidError> for StateError {
    fn from(source: GenerateSidError) -> Self {
        Self::Sid(source)
    }
}

/// 按真实环境（`$HOME`、进程当前目录）由身份生成期望键。
fn expected_key(tool: &str, cwd: &str, instance_id: &str) -> Result<String, StateError> {
    // 列表通常都是绝对路径，逐条查询 HOME 和进程工作目录没有必要。
    if cwd.starts_with('/') {
        return Ok(generate_sid(tool, cwd, "", "", Some(instance_id))?);
    }
    let home = crate::home_from_env();
    let current = std::env::current_dir()
        .map_or_else(|_| String::new(), |p| p.to_string_lossy().into_owned());
    Ok(generate_sid(tool, cwd, &home, &current, Some(instance_id))?)
}

/// 默认状态目录：`$XDG_STATE_HOME/<appname>/sidekick`，否则
/// `~/.local/state/<appname>/sidekick`；`appname` 为 `$NVIM_APPNAME` 或 `nvim`。
///
/// # Errors
///
/// 无 XDG 且无 home 时返回 [`StateError::NoHome`]。
pub fn default_dir() -> Result<PathBuf, StateError> {
    default_dir_with(
        &crate::env_str("NVIM_APPNAME"),
        &crate::env_str("XDG_STATE_HOME"),
        &crate::home_from_env(),
    )
}

/// [`default_dir`] 的注入版本，供测试使用虚拟环境（空 appname 视为 `nvim`）。
///
/// # Errors
///
/// 无 XDG 且 home 为空时返回 [`StateError::NoHome`]。
pub fn default_dir_with(
    nvim_appname: &str,
    xdg_state_home: &str,
    home: &str,
) -> Result<PathBuf, StateError> {
    let appname = if nvim_appname.is_empty() {
        "nvim"
    } else {
        nvim_appname
    };
    let base = if !xdg_state_home.is_empty() {
        xdg_state_home.to_owned()
    } else if !home.is_empty() {
        crate::join_clean(&[home, ".local", "state"])
    } else {
        return Err(StateError::NoHome);
    };
    Ok(PathBuf::from(crate::join_clean(&[
        &base, appname, "sidekick",
    ])))
}

/// 列出目录中全部有效会话记录，按修改时间由新到旧（稳定排序，
//  同刻时保持文件名次序，与 Go 的 ReadDir 排序后稳定排序一致）。
///
/// 目录不存在时返回空列表（与 Go 的 `nil, nil`）；其余读取错误返回
/// [`StateError::Io`]。无效文件一律静默跳过：非 `.json` 结尾、目录、
/// 读不到/超过大小上限、JSON 损坏或字段类型错误、工具/目录为空、
/// 键与内容 SID 不一致、会话对象 id 空白者。
///
/// # Errors
///
/// 列目录失败（非不存在）时返回 [`StateError::Io`]。
pub fn list(dir: &Path) -> Result<Vec<Record>, StateError> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StateError::Io(e)),
    };
    let mut names: Vec<(String, Option<SystemTime>)> = Vec::new();
    for entry in read_dir {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let mod_time = entry.metadata().ok().and_then(|m| m.modified().ok());
        names.push((name, mod_time));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    let mut recs = Vec::new();
    for (name, mod_time) in names {
        if let Some(rec) = parse_file(dir, &name, mod_time) {
            recs.push(rec);
        }
    }
    recs.sort_by_key(|a| std::cmp::Reverse(a.mod_time));
    Ok(recs)
}

/// 按键读取一条记录，不扫描整个目录。
///
/// dir/键为空白、键含 `..` 或斜杠（`/` 与 `\`）时返回 `None`；
/// 文件缺失、损坏或校验未过时同样返回 `None`，原始原因不外泄到键形态之外。
pub fn read(dir: &Path, key: &str) -> Option<Record> {
    if dir.to_string_lossy().trim().is_empty()
        || key.trim().is_empty()
        || key.contains("..")
        || key.contains('/')
        || key.contains('\\')
    {
        return None;
    }
    parse_file(dir, &format!("{key}.json"), None)
}

/// 读取并校验单个状态文件；失败一律为 None（调用方以跳过处理）。
fn parse_file(dir: &Path, name: &str, mod_time: Option<SystemTime>) -> Option<Record> {
    let path = dir.join(name);
    let raw = read_limited(&path, MAX_STATE_FILE_BYTES).ok()?;
    let key = name.strip_suffix(".json")?;
    let mod_time = match mod_time {
        Some(m) => Some(m),
        None => std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok()),
    };
    parse_record(&raw, key, mod_time)
}

/// 从字节解析并校验一条记录（类型错误与旧格式均拒绝）。
fn parse_record(raw: &[u8], key: &str, mod_time: Option<SystemTime>) -> Option<Record> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    let obj = value.as_object()?;
    let tool = str_field(obj, "tool")?.unwrap_or_default();
    let cwd = str_field(obj, "cwd")?.unwrap_or_default();
    if tool.is_empty() || cwd.is_empty() {
        return None;
    }
    let instance_id = str_field(obj, "instance_id")?
        .unwrap_or_default()
        .to_owned();
    let title = str_field(obj, "title")?.unwrap_or_default().to_owned();
    let runtime_pid = int_field(obj, "runtime_pid")?;
    let conversation = parse_conversation(obj.get("conversation"))?;
    if conversation
        .as_ref()
        .is_some_and(|conv| conv.id.trim().is_empty())
    {
        return None;
    }
    let forked_from = parse_forked_from(obj.get("forked_from"))?;
    if expected_key(tool, cwd, &instance_id).ok()? != key {
        return None;
    }
    Some(Record {
        key: key.to_owned(),
        tool: tool.to_owned(),
        cwd: cwd.to_owned(),
        instance_id,
        title,
        conversation,
        forked_from,
        runtime_pid,
        mod_time,
    })
}

/// 读取可选字符串字段：缺失/null 为 None，字符串为 Some，其余类型为 None 中的错误信号。
///
/// 返回外层的 None 表示类型错误（记录应拒绝），中层 None 表示缺失。
fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<Option<&'a str>> {
    match obj.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.as_str())),
        Some(_) => None,
    }
}

/// 读取可选整数（pid）字段：缺失/null 为 0，整数为其值，其余类型拒绝。
fn int_field(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    match obj.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|v| v.fract() == 0.0).map(|v| v as i64)),
        Some(_) => None,
    }
}

/// 解析 `conversation`：缺失/null 为 None，对象为 Some，其余形态（旧格式裸字符串等）拒绝。
fn parse_conversation(value: Option<&Value>) -> Option<Option<Conversation>> {
    let Some(value) = value else {
        return Some(None);
    };
    if value.is_null() {
        return Some(None);
    }
    let obj = value.as_object()?;
    let resumable = match obj.get("resumable") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return None,
    };
    let data = match obj.get("data") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return None,
    };
    Some(Some(Conversation {
        id: str_field(obj, "id")?.unwrap_or_default().to_owned(),
        provider: str_field(obj, "provider")?.unwrap_or_default().to_owned(),
        resumable,
        data,
    }))
}

/// 解析 `forked_from`：缺失/null 为 None，对象为 Some，其余类型拒绝。
fn parse_forked_from(value: Option<&Value>) -> Option<Option<ForkInfo>> {
    let Some(value) = value else {
        return Some(None);
    };
    if value.is_null() {
        return Some(None);
    }
    let obj = value.as_object()?;
    Some(Some(ForkInfo {
        provider: str_field(obj, "provider")?.unwrap_or_default().to_owned(),
        id: str_field(obj, "id")?.unwrap_or_default().to_owned(),
        title: str_field(obj, "title")?.unwrap_or_default().to_owned(),
    }))
}

/// 原子持久化一条记录到 `<dir>/<key>.json`（0600，含 `.bak` 备份旧版本）。
///
/// 校验：dir/key/tool/cwd 的修剪值非空（原值写入）、键不含斜杠与 `..`、
/// 键等于由身份生成的 SID（不匹配返回 [`StateError::KeyMismatch`]）；
/// 目录不存在时递归创建（Unix 下 0755）。空白会话 id 的会话整体省略，
/// 空 provider 回填工具名，空实例号/标题/零 pid 按 `omitempty` 省略，
/// 空 data 映射写为 `null`（与 Go 的 nil map 一致）。
/// 写入顺序为：尽力原子备份旧版到 `.bak`，再同步并原子替换主文件；
/// 重命名失败时删除临时文件，原文件不变。
///
/// # Errors
///
/// 必填缺失或键形态非法时返回 [`StateError::Invalid`]，键不一致时
/// 返回 [`StateError::KeyMismatch`]，其余为 [`StateError::Io`]。
pub fn save(dir: &Path, rec: &Record) -> Result<(), StateError> {
    if dir.to_string_lossy().trim().is_empty()
        || rec.key.trim().is_empty()
        || rec.tool.trim().is_empty()
        || rec.cwd.trim().is_empty()
    {
        return Err(StateError::Invalid("dir, key, tool, and cwd are required"));
    }
    if rec.key.contains('/') || rec.key.contains('\\') || rec.key.contains("..") {
        return Err(StateError::Invalid("key contains path separators"));
    }
    if expected_key(&rec.tool, &rec.cwd, &rec.instance_id)? != rec.key {
        return Err(StateError::KeyMismatch);
    }
    create_dir_0755(dir)?;

    let conversation = rec
        .conversation
        .as_ref()
        .filter(|c| !c.id.trim().is_empty());
    let mut payload = Map::new();
    payload.insert("tool".into(), Value::String(rec.tool.clone()));
    payload.insert("cwd".into(), Value::String(rec.cwd.clone()));
    if !rec.instance_id.is_empty() {
        payload.insert("instance_id".into(), Value::String(rec.instance_id.clone()));
    }
    if !rec.title.is_empty() {
        payload.insert("title".into(), Value::String(rec.title.clone()));
    }
    if let Some(conv) = conversation {
        let provider = if conv.provider.is_empty() {
            rec.tool.clone()
        } else {
            conv.provider.clone()
        };
        let data = if conv.data.is_empty() {
            Value::Null
        } else {
            Value::Object(conv.data.clone())
        };
        let mut conv_obj = Map::new();
        conv_obj.insert("id".into(), Value::String(conv.id.clone()));
        conv_obj.insert("provider".into(), Value::String(provider));
        conv_obj.insert("resumable".into(), Value::Bool(conv.resumable));
        conv_obj.insert("data".into(), data);
        payload.insert("conversation".into(), Value::Object(conv_obj));
    }
    if let Some(fork) = &rec.forked_from {
        let mut fork_obj = Map::new();
        fork_obj.insert("provider".into(), Value::String(fork.provider.clone()));
        fork_obj.insert("id".into(), Value::String(fork.id.clone()));
        fork_obj.insert("title".into(), Value::String(fork.title.clone()));
        payload.insert("forked_from".into(), Value::Object(fork_obj));
    }
    if rec.runtime_pid != 0 {
        payload.insert("runtime_pid".into(), Value::Number(rec.runtime_pid.into()));
    }
    let data = serde_json::to_string(&Value::Object(payload))
        .map_err(|e| StateError::Io(io::Error::new(io::ErrorKind::InvalidData, e.to_string())))?;

    let target = dir.join(format!("{}.json", rec.key));
    if data.len() as u64 > MAX_STATE_FILE_BYTES {
        return Err(StateError::Invalid("state file too large"));
    }
    if target.symlink_metadata().is_ok_and(|m| m.is_file())
        && let Ok(old) = read_limited(&target, MAX_STATE_FILE_BYTES)
    {
        let _ = crate::atomic::replace(&target.with_extension("json.bak"), &old);
    }
    crate::atomic::replace(&target, data.as_bytes())?;
    Ok(())
}

/// 递归创建目录，Unix 下新建目录权限为 0755（与基线 `MkdirAll(dir, 0755)` 对应）。
fn create_dir_0755(dir: &Path) -> Result<(), StateError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o755);
        builder.create(dir)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

/// 有界读取整个文件（超过上限视为错误由调用方处置）。
fn read_limited(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut buf = Vec::new();
    (&mut file).take(max + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    Ok(buf)
}

/// Neovim RPC 服务器注册记录（`nvim-servers.json` 的条目与运行时发现项）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvimServerRecord {
    /// socket 路径。
    pub server: String,
    /// 服务器工作目录；注册表为空且 pid 已知时由 `/proc/<pid>/cwd` 补全。
    pub cwd: String,
    /// 服务器进程 pid；运行时发现项从 socket 文件名解析，未知时为 0。
    pub pid: i64,
    /// 注册/发现更新时间（Unix 秒）。
    pub updated_at: i64,
}

/// 列出存活的 Neovim 服务器：注册表（`<dir>/nvim-servers.json`）与
/// `$XDG_RUNTIME_DIR/nvim.*.0`（缺省 `/run/user/<uid>`）中的 socket。
///
/// 注册表可为对象映射（键即 socket 路径）或数组；整体解析失败视为
/// 无注册项。已注册项要求 server 非空、pid 存活（pid ≤ 0 视为存活，
/// 与基线一致）且路径存在。运行时项要求为 socket 且文件名中的 pid
/// 不为已死进程；已被注册表包含的路径不重复。结果按更新时间由新到旧。
pub fn list_nvim_servers(dir: &Path) -> Vec<NvimServerRecord> {
    let runtime = crate::env_str("XDG_RUNTIME_DIR");
    let runtime_dir = if runtime.is_empty() {
        format!("/run/user/{}", crate::current_uid())
    } else {
        runtime
    };
    list_nvim_servers_with_runtime(dir, Path::new(&runtime_dir))
}

/// [`list_nvim_servers`] 的注入版本（`runtime_dir` 由调用方显式给定）。
pub fn list_nvim_servers_with_runtime(dir: &Path, runtime_dir: &Path) -> Vec<NvimServerRecord> {
    let mut by_server: std::collections::BTreeMap<String, NvimServerRecord> = Default::default();
    if !dir.to_string_lossy().trim().is_empty()
        && let Ok(raw) = read_limited(&dir.join("nvim-servers.json"), MAX_STATE_FILE_BYTES)
    {
        for mut rec in parse_nvim_registry(&raw) {
            if rec.server.is_empty() || !pid_alive(rec.pid) {
                continue;
            }
            if std::fs::metadata(&rec.server).is_err() {
                continue;
            }
            if rec.cwd.is_empty() && rec.pid > 0 {
                rec.cwd = proc_cwd(rec.pid);
            }
            by_server.insert(rec.server.clone(), rec);
        }
    }

    if let Ok(entries) = std::fs::read_dir(runtime_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("nvim.") || !name.ends_with(".0") {
                continue;
            }
            let pid = parse_nvim_socket_pid(&name);
            let sock = entry.path().to_string_lossy().into_owned();
            if by_server.contains_key(&sock) {
                continue;
            }
            if pid > 0 && !pid_alive(pid) {
                continue;
            }
            let Ok(info) = entry.metadata() else { continue };
            #[cfg(unix)]
            let is_socket = {
                use std::os::unix::fs::FileTypeExt;
                info.file_type().is_socket()
            };
            #[cfg(not(unix))]
            let is_socket = info.file_type().is_file();
            if !is_socket {
                continue;
            }
            let updated = info
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .unwrap_or(0);
            by_server.insert(
                sock.clone(),
                NvimServerRecord {
                    server: sock,
                    cwd: proc_cwd(pid),
                    pid,
                    updated_at: updated,
                },
            );
        }
    }

    let mut out: Vec<NvimServerRecord> = by_server.into_values().collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    out
}

/// 严格解析注册表：先对象映射、再数组；任一套整体类型不符即视为无注册项（与 Go 两段 Unmarshal 一致）。
fn parse_nvim_registry(raw: &[u8]) -> Vec<NvimServerRecord> {
    let Ok(value) = serde_json::from_slice::<Value>(raw) else {
        return Vec::new();
    };
    if let Some(obj) = value.as_object() {
        let mut recs = Vec::new();
        for (key, entry) in obj {
            let Some(rec) = parse_nvim_entry(entry) else {
                return Vec::new();
            };
            let mut rec = rec;
            if rec.server.is_empty() {
                rec.server = key.clone();
            }
            recs.push(rec);
        }
        return recs;
    }
    if let Some(arr) = value.as_array() {
        let mut recs = Vec::new();
        for entry in arr {
            let Some(rec) = parse_nvim_entry(entry) else {
                return Vec::new();
            };
            recs.push(rec);
        }
        return recs;
    }
    Vec::new()
}

/// 解析注册表单条（对象；字段类型错误返回 None 表示整表无效）。
fn parse_nvim_entry(value: &Value) -> Option<NvimServerRecord> {
    let obj = value.as_object()?;
    Some(NvimServerRecord {
        server: str_field(obj, "server")?.unwrap_or_default().to_owned(),
        cwd: str_field(obj, "cwd")?.unwrap_or_default().to_owned(),
        pid: int_field(obj, "pid")?,
        updated_at: int_field(obj, "updated_at")?,
    })
}

/// pid 是否存活。pid ≤ 0 恒为 true（基线约定：未知 pid 不过滤）；
/// 用信号 0 探测进程。无权发信号同样说明进程存在。
fn pid_alive(pid: i64) -> bool {
    use rustix::process::{Pid, test_kill_process};
    if pid <= 0 {
        return true;
    }
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .is_some_and(|id| matches!(test_kill_process(id), Ok(()) | Err(rustix::io::Errno::PERM)))
}

/// 解析运行时 socket 名中的 pid（对照 Go `parseNvimSocketPID`）：
/// 去 `nvim.` 前缀后取第一个 `.` 之前的段解析为正整数，其余情形为 0
/// （0 表示 pid 未知，滤除规则与基线一致：不因未知 pid 排除 socket）。
fn parse_nvim_socket_pid(name: &str) -> i64 {
    let Some(rest) = name.strip_prefix("nvim.") else {
        return 0;
    };
    let Some((pid_str, _)) = rest.split_once('.') else {
        return 0;
    };
    if pid_str.is_empty() {
        return 0;
    }
    match pid_str.parse::<i64>() {
        Ok(pid) if pid > 0 => pid,
        _ => 0,
    }
}

/// 读取 `/proc/<pid>/cwd` 并词法清理；失败或 pid ≤ 0 时为空串。
fn proc_cwd(pid: i64) -> String {
    if pid <= 0 {
        return String::new();
    }
    match std::fs::read_link(format!("/proc/{pid}/cwd")) {
        Ok(target) => {
            let s = target.to_string_lossy();
            if s.trim().is_empty() {
                String::new()
            } else {
                crate::clean_path(&s)
            }
        }
        Err(_) => String::new(),
    }
}
