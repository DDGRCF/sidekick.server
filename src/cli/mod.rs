//! 二进制入口的参数解析（对照 `cmd/sidekick-bridge/main.go` 与 `cmd/sidekick-relay/main.go`）。
//!
//! 保留原有守护进程标志解析。Docklet 的本地命令在 control 中校验与执行。

mod control;
pub use control::run_control;
use std::collections::BTreeMap;

/// 用法说明（与基线逐字一致）。
pub const BRIDGE_USAGE: &str =
    "usage: sidekick-bridge <serve|stop|status|ctl|login|logout|whoami|enroll|version>";
/// `ctl` 子命令用法。
pub const CTL_USAGE: &str = "usage: sidekick-bridge ctl <sessions|start|capture|input|keys|stop|status|messages|history> [flags]";

/// 桥接二进制的第一个位置参数解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeCommand {
    /// 打印版本。
    Version,
    /// 启动守护进程。
    Serve,
    /// 请求守护进程退出。
    Stop,
    /// 查询守护进程状态。
    Status,
    /// 本地控制客户端。
    Ctl,
    /// 设备登录。
    Login,
    /// 注销。
    Logout,
    /// 当前身份。
    Whoami,
    /// 配对注册。
    Enroll,
    /// 无参数或未知子命令（携带原参数）。
    Invalid,
}

/// 解析桥接命令。
pub fn parse_bridge_command(args: &[String]) -> BridgeCommand {
    let Some(first) = args.first() else {
        return BridgeCommand::Invalid;
    };
    match first.as_str() {
        "-version" | "--version" | "version" => BridgeCommand::Version,
        "serve" => BridgeCommand::Serve,
        "stop" => BridgeCommand::Stop,
        "status" => BridgeCommand::Status,
        "ctl" => BridgeCommand::Ctl,
        "login" => BridgeCommand::Login,
        "logout" => BridgeCommand::Logout,
        "whoami" => BridgeCommand::Whoami,
        "enroll" => BridgeCommand::Enroll,
        _ => BridgeCommand::Invalid,
    }
}

/// 通用标志解析：支持 `-f v`、`-f=v`、`--f v`、布尔 `-b` / `-b=true|false`。
///
/// 与 Go `flag` 相同：遇到第一个非标志参数即停止（其余忽略）。
///
/// # Errors
/// 未知标志、缺值、布尔值非法时返回错误。
pub fn parse_flags(
    args: &[String],
    bool_flags: &[&str],
    value_flags: &[&str],
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            break;
        }
        let trimmed = arg.trim_start_matches('-');
        let (name, inline) = match trimmed.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (trimmed, None),
        };
        if bool_flags.contains(&name) {
            let value = match inline {
                None => "true".to_owned(),
                Some(raw) => match raw.as_str() {
                    "true" | "1" | "t" | "TRUE" | "True" => "true".to_owned(),
                    "false" | "0" | "f" | "FALSE" | "False" => "false".to_owned(),
                    _ => return Err(format!("invalid boolean value {raw:?} for -{name}")),
                },
            };
            out.insert(name.to_owned(), value);
            index += 1;
            continue;
        }
        if value_flags.contains(&name) {
            let value = match inline {
                Some(value) => value,
                None => {
                    let next = args
                        .get(index + 1)
                        .ok_or_else(|| format!("flag needs an argument: -{name}"))?;
                    index += 1;
                    next.clone()
                }
            };
            out.insert(name.to_owned(), value);
            index += 1;
            continue;
        }
        return Err(format!("flag provided but not defined: -{name}"));
    }
    Ok(out)
}

fn get_flag(flags: &BTreeMap<String, String>, name: &str, default: &str) -> String {
    flags
        .get(name)
        .cloned()
        .unwrap_or_else(|| default.to_owned())
}

fn get_bool(flags: &BTreeMap<String, String>, name: &str) -> bool {
    flags
        .get(name)
        .map(|value| value == "true")
        .unwrap_or(false)
}

/// `serve` 子命令标志。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServeFlags {
    /// 可选的隔离 Relay 身份目录。空值时只监听本地控制面。
    pub relay_dir: String,
    /// 配置文件路径（空则用默认）。
    pub config: String,
    /// Unix socket 路径（空则用默认）。
    pub socket: String,
}

/// 解析 `serve` 标志。
///
/// # Errors
/// 标志非法时返回错误。
pub fn parse_serve_flags(args: &[String]) -> Result<ServeFlags, String> {
    let flags = parse_flags(args, &[], &["config", "socket", "relay-dir"])?;
    Ok(ServeFlags {
        relay_dir: get_flag(&flags, "relay-dir", ""),
        config: get_flag(&flags, "config", ""),
        socket: get_flag(&flags, "socket", ""),
    })
}

/// `ctl` 子命令的完整请求参数。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CtlFlags {
    /// 子命令（`sessions`/`start`/`capture`/…）。
    pub cmd: String,
    /// socket 路径。
    pub socket: String,
    /// 会话 id。
    pub id: String,
    /// 工具名。
    pub tool: String,
    /// 工作目录。
    pub cwd: String,
    /// 要恢复的会话 id。
    pub resume: String,
    /// 实例号。
    pub instance: String,
    /// 输入文本。
    pub text: String,
    /// 输入后是否回车。
    pub submit: bool,
    /// 逗号分隔的按键列表。
    pub keys: Vec<String>,
    /// 抓屏行数（默认 2000）。
    pub lines: i64,
    /// 会话 id（消息/历史）。
    pub conv: String,
    /// 起始序号。
    pub after: u64,
    /// 条数上限（默认 100）。
    pub limit: u32,
}

/// 解析 `ctl <sub> [flags]`；子命令缺失返回 [`CTL_USAGE`]。
///
/// # Errors
/// 子命令缺失或标志非法时返回错误。
pub fn parse_ctl_flags(args: &[String]) -> Result<CtlFlags, String> {
    let Some(sub) = args.first() else {
        return Err(CTL_USAGE.to_owned());
    };
    let flags = parse_flags(
        &args[1..],
        &["submit"],
        &[
            "socket", "id", "tool", "cwd", "resume", "instance", "text", "key", "lines", "conv",
            "after", "limit",
        ],
    )?;
    let lines = get_flag(&flags, "lines", "2000")
        .parse::<i64>()
        .map_err(|_| "invalid value for -lines".to_owned())?;
    let after = get_flag(&flags, "after", "0")
        .parse::<u64>()
        .map_err(|_| "invalid value for -after".to_owned())?;
    let limit = get_flag(&flags, "limit", "100")
        .parse::<u32>()
        .map_err(|_| "invalid value for -limit".to_owned())?;
    let key_flag = get_flag(&flags, "key", "");
    let keys = if key_flag.is_empty() {
        Vec::new()
    } else {
        key_flag.split(',').map(str::to_owned).collect()
    };
    Ok(CtlFlags {
        cmd: sub.clone(),
        socket: get_flag(&flags, "socket", ""),
        id: get_flag(&flags, "id", ""),
        tool: get_flag(&flags, "tool", ""),
        cwd: get_flag(&flags, "cwd", ""),
        resume: get_flag(&flags, "resume", ""),
        instance: get_flag(&flags, "instance", ""),
        text: get_flag(&flags, "text", ""),
        submit: get_bool(&flags, "submit"),
        keys,
        lines,
        conv: get_flag(&flags, "conv", ""),
        after,
        limit,
    })
}

/// `login` 子命令标志。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoginFlags {
    /// 配置文件路径。
    pub config: String,
    /// relay URL 覆盖。
    pub relay: String,
    /// 设备名覆盖。
    pub name: String,
    /// 本地回环自动批准设备码。
    pub dev: bool,
}

/// 解析 `login` 标志。
///
/// # Errors
/// 标志非法时返回错误。
pub fn parse_login_flags(args: &[String]) -> Result<LoginFlags, String> {
    let flags = parse_flags(args, &["dev"], &["config", "relay", "name"])?;
    Ok(LoginFlags {
        config: get_flag(&flags, "config", ""),
        relay: get_flag(&flags, "relay", ""),
        name: get_flag(&flags, "name", ""),
        dev: get_bool(&flags, "dev"),
    })
}

/// `stop`/`status` 共用标志。
///
/// # Errors
/// 标志非法时返回错误。
pub fn parse_socket_flags(args: &[String]) -> Result<String, String> {
    let flags = parse_flags(args, &[], &["socket"])?;
    Ok(get_flag(&flags, "socket", ""))
}

/// `enroll` 子命令标志。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnrollFlags {
    /// socket 路径。
    pub socket: String,
    /// PNG 二维码输出路径。
    pub png: String,
}

/// 解析 `enroll` 标志（`png` 默认值由调用方传入）。
///
/// # Errors
/// 标志非法时返回错误。
pub fn parse_enroll_flags(args: &[String], default_png: &str) -> Result<EnrollFlags, String> {
    let flags = parse_flags(args, &[], &["socket", "png"])?;
    Ok(EnrollFlags {
        socket: get_flag(&flags, "socket", ""),
        png: get_flag(&flags, "png", default_png),
    })
}

/// 默认的 enroller 二维码输出路径。
pub fn default_enroll_png(home: &str) -> String {
    format!("{home}/.local/state/sidekick-bridge/enroll-qr.png")
}

/// 解析配置文件路径：显式标志优先，否则用默认路径。
pub fn resolve_cfg_path(flag_value: &str, default_path: &str) -> String {
    if flag_value.is_empty() {
        default_path.to_owned()
    } else {
        flag_value.to_owned()
    }
}

/// relay 二进制的启动参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayArgs {
    /// 是否只打印版本。
    pub version: bool,
    /// 配置路径（默认 `/etc/sidekick-relay/relay.toml`）。
    pub config: String,
}

/// 默认 relay 配置路径。
pub const DEFAULT_RELAY_CONFIG: &str = "/etc/sidekick-relay/relay.toml";

/// 解析 relay 启动参数。
///
/// # Errors
/// 标志非法时返回错误。
pub fn parse_relay_args(args: &[String]) -> Result<RelayArgs, String> {
    let flags = parse_flags(args, &["version"], &["config"])?;
    Ok(RelayArgs {
        version: get_bool(&flags, "version"),
        config: get_flag(&flags, "config", DEFAULT_RELAY_CONFIG),
    })
}
