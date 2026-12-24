//! Docklet 本地 CLI。命令行与标准输入共用命令表和参数校验。
mod media;
mod ui;
use crate::local_rpc::{LocalError, MAX_REQUEST_LINE_BYTES, client, error_code_name, parse_keys};
use serde_json::{Map, Value, json};
use std::io::{Read, Write};
use std::path::PathBuf;

type Fields = Map<String, Value>;
type Result<T> = std::result::Result<T, LocalError>;

struct Command {
    name: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    write: bool,
    api: u8,
    help: &'static str,
}

const fn cmd(
    name: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
    write: bool,
    api: u8,
    help: &'static str,
) -> Command {
    Command {
        name,
        required,
        optional,
        write,
        api,
        help,
    }
}

const TARGET: &[&str] = &["id", "conv"];
const COMMANDS: &[Command] = &[
    cmd(
        "capabilities",
        &[],
        &[],
        false,
        0,
        "离线查询命令、参数和所需 Bridge 版本",
    ),
    cmd(
        "status",
        &[],
        &[],
        false,
        0,
        "查询 Bridge 状态和本地接口版本",
    ),
    cmd("tools", &[], &[], false, 1, "列出 Agent 及安装状态"),
    cmd("workspaces", &[], &[], false, 1, "列出已授权工作区"),
    cmd(
        "files",
        &["cwd"],
        &["query", "limit"],
        false,
        1,
        "搜索工作区文件索引",
    ),
    cmd(
        "sessions",
        &[],
        &["tool", "cwd"],
        false,
        0,
        "列出会话，可按工具和目录精确过滤",
    ),
    cmd("session", &["id"], &[], false, 0, "查看指定会话"),
    cmd(
        "start",
        &["tool", "cwd"],
        &["resume", "instance"],
        true,
        0,
        "启动或恢复原生会话",
    ),
    cmd("stop", &["id"], &[], true, 0, "关闭指定会话"),
    cmd(
        "history",
        &[],
        &["tool", "cwd", "limit"],
        false,
        0,
        "浏览历史对话",
    ),
    cmd(
        "messages",
        &["tool", "conv"],
        &["after", "limit"],
        false,
        0,
        "读取对话消息",
    ),
    cmd(
        "upload",
        &["id", "conv", "file"],
        &[],
        true,
        1,
        "将本地文件保存到对应会话的附件目录",
    ),
    cmd(
        "download",
        &["media_id", "output"],
        &[],
        true,
        1,
        "按附件 ID 下载到新文件",
    ),
    cmd(
        "attachments",
        &["tool", "conv"],
        &["after", "limit"],
        false,
        0,
        "列出消息页中的附件及对应序号",
    ),
    cmd(
        "send",
        &["id", "conv", "text"],
        &["file"],
        true,
        0,
        "发送原生消息，可用 --stdin 传正文",
    ),
    cmd(
        "watch",
        TARGET,
        &["after", "anchor"],
        false,
        0,
        "持续输出 JSON Lines 事件",
    ),
    cmd(
        "result",
        &["id", "conv", "after", "anchor"],
        &[],
        false,
        0,
        "读取事件对应的工具结果",
    ),
    cmd("interrupt", TARGET, &[], true, 1, "中断当前回合，保留会话"),
    cmd(
        "config",
        TARGET,
        &[],
        false,
        1,
        "查看模型配置和运行状态快照",
    ),
    cmd(
        "commands",
        TARGET,
        &[],
        false,
        1,
        "列出 Agent 声明的斜杠命令",
    ),
    cmd(
        "ui",
        &["ui"],
        &["id", "conv", "wait"],
        true,
        1,
        "通过 --stdin 创建、更新、查询或关闭 A2UI 界面",
    ),
    cmd("requests", TARGET, &[], false, 1, "列出待确认的审批和问题"),
    cmd(
        "respond",
        &["id", "conv", "reply"],
        &[],
        true,
        1,
        "用 --stdin 传入结构化答复",
    ),
    cmd("capture", &["id"], &["lines"], false, 0, "读取终端快照"),
    cmd(
        "input",
        &["id", "text"],
        &["submit"],
        true,
        0,
        "输入终端文本，可用 --stdin 传正文",
    ),
    cmd(
        "keys",
        &["id", "keys"],
        &[],
        true,
        0,
        "发送逗号分隔的终端按键",
    ),
];

fn capabilities() -> Value {
    let mut commands = Fields::new();
    for spec in COMMANDS {
        commands.insert(
            spec.name.into(),
            json!({
                "required": spec.required,
                "optional": spec.optional,
                "write": spec.write,
                "stream": spec.name == "watch",
                "min_bridge_api": spec.api,
                "description": spec.help,
            }),
        );
    }
    json!({
        "ok": true, "version": 1, "commands": commands, "transport":"unix",
        "input":"call", "output":"jsonl", "send_file_min_bridge_api":1,
        "limits":{"upload_bytes":crate::bridge::media::MAX_UPLOAD_MEDIA_BYTES,
            "download_bytes":crate::bridge::media::MAX_STREAM_MEDIA_BYTES,
            "request_bytes":MAX_REQUEST_LINE_BYTES}
    })
}

fn usage(out: &mut impl Write, name: Option<&str>) -> Result<()> {
    let mut help = String::from(
        "Docklet CLI v1\n  docklet <command> [--socket PATH] [--stdin] [flags]\n  docklet call [--socket PATH] < request.json\n\n",
    );
    for c in COMMANDS.iter().filter(|c| name.is_none_or(|n| n == c.name)) {
        let mut args = String::new();
        for key in c.required {
            if matches!(*key, "text" | "reply" | "ui") {
                args.push_str(&format!(" (--{key} <{key}> | --stdin)"));
            } else {
                args.push_str(&format!(" --{key} <{key}>"));
            }
        }
        for key in c.optional {
            if matches!(*key, "submit" | "wait") {
                args.push_str(&format!(" [--{key}]"));
            } else {
                args.push_str(&format!(" [--{key} <{key}>]"));
            }
        }
        help.push_str(&format!("  {}{}\n      {}\n", c.name, args, c.help));
    }
    out.write_all(help.as_bytes())
        .map_err(|_| LocalError::internal("stdout closed"))
}

fn stdin_bytes(input: &mut impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input
        .take(MAX_REQUEST_LINE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| LocalError::invalid("cannot read stdin"))?;
    if bytes.len() > MAX_REQUEST_LINE_BYTES {
        return Err(LocalError::invalid("stdin too large"));
    }
    Ok(bytes)
}

fn argument(key: &str, raw: &str) -> Result<Value> {
    match key {
        "limit" | "lines" | "after" => raw
            .parse::<u64>()
            .map(Value::from)
            .map_err(|_| LocalError::invalid("expected unsigned integer")),
        "keys" => Ok(Value::Array(raw.split(',').map(Value::from).collect())),
        "reply" | "ui" => {
            serde_json::from_str(raw).map_err(|_| LocalError::invalid("expected JSON object"))
        }
        _ => Ok(raw.into()),
    }
}

fn parse(args: &[String], input: &mut impl Read) -> Result<(PathBuf, Fields)> {
    let mut args = args.iter();
    let name = args
        .next()
        .ok_or_else(|| LocalError::invalid("command required"))?;
    let mut socket = None;
    let mut stdin = false;
    let mut fields = Fields::new();
    while let Some(arg) = args.next() {
        let flag = arg
            .strip_prefix("--")
            .ok_or_else(|| LocalError::invalid("expected --flag"))?;
        let (key, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(k, v)| (k, Some(v)));
        let normalized = key.replace('-', "_");
        let key = normalized.as_str();
        if key == "stdin"
            && !stdin
            && inline.is_none()
            && matches!(name.as_str(), "input" | "send" | "respond" | "ui")
        {
            stdin = true;
            continue;
        }
        if matches!(key, "submit" | "wait") && inline.is_none() && !fields.contains_key(key) {
            fields.insert(key.into(), true.into());
            continue;
        }
        if matches!(key, "stdin" | "cmd" | "submit" | "wait") || fields.contains_key(key) {
            return Err(LocalError::invalid("unknown or repeated flag"));
        }
        let raw = inline
            .or_else(|| {
                args.next()
                    .map(String::as_str)
                    .filter(|s| !s.starts_with("--"))
            })
            .ok_or_else(|| LocalError::invalid("missing flag value"))?;
        if key == "socket" {
            if raw.is_empty() || socket.is_some() {
                return Err(LocalError::invalid("invalid socket"));
            }
            socket = Some(PathBuf::from(raw));
        } else {
            fields.insert(key.into(), argument(key, raw)?);
        }
    }
    if name == "call" {
        if !fields.is_empty() {
            return Err(LocalError::invalid("call only accepts --socket"));
        }
        fields = serde_json::from_slice(&stdin_bytes(input)?)
            .map_err(|_| LocalError::invalid("expected one JSON object"))?;
    } else {
        fields.insert("cmd".into(), name.clone().into());
        if stdin {
            let key = match name.as_str() {
                "respond" => "reply",
                "ui" => "ui",
                _ => "text",
            };
            if fields.contains_key(key) {
                return Err(LocalError::invalid("ambiguous stdin and flag"));
            }
            let bytes = stdin_bytes(input)?;
            fields.insert(
                key.into(),
                argument(
                    key,
                    std::str::from_utf8(&bytes)
                        .map_err(|_| LocalError::invalid("expected UTF-8"))?,
                )?,
            );
        }
    }
    Ok((
        socket.unwrap_or_else(crate::config::default_bridge_socket_path),
        fields,
    ))
}

fn validate(fields: &Fields) -> Result<&'static Command> {
    let spec = COMMANDS
        .iter()
        .find(|c| fields.get("cmd").and_then(Value::as_str) == Some(c.name))
        .ok_or_else(|| LocalError::invalid("unknown command, see docklet --help"))?;
    for key in spec.required {
        if !fields.contains_key(*key) {
            return Err(LocalError::invalid(format!("missing {key}")));
        }
    }
    for (key, value) in fields {
        let key = key.as_str();
        if key == "cmd" {
            continue;
        }
        if !spec.required.contains(&key) && !spec.optional.contains(&key) {
            return Err(LocalError::invalid("unexpected field for command"));
        }
        let valid = match key {
            "keys" => {
                let names: Vec<String> = serde_json::from_value(value.clone())
                    .map_err(|_| LocalError::invalid("expected array of keys"))?;
                !names.is_empty() && parse_keys(&names).is_ok()
            }
            "lines" => value.as_u64().is_some_and(|n| (1..=10000).contains(&n)),
            "limit" => value
                .as_u64()
                .is_some_and(|n| (1..=if spec.name == "files" { 1000 } else { 500 }).contains(&n)),
            "after" => value
                .as_u64()
                .is_some_and(|n| n > 0 || spec.name != "result"),
            "reply" | "ui" => value.is_object(),
            "submit" | "wait" => value.is_boolean(),
            _ => value
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() || (key == "text" && spec.name == "input")),
        };
        if !valid {
            return Err(LocalError::invalid(format!("invalid {key}")));
        }
    }
    if spec.name == "ui" && fields.contains_key("id") != fields.contains_key("conv") {
        return Err(LocalError::invalid(
            "--id and --conv must be specified together",
        ));
    }
    let resume = fields
        .get("after")
        .and_then(Value::as_u64)
        .is_some_and(|n| n > 0);
    if spec.name == "watch" && resume != fields.contains_key("anchor") {
        return Err(LocalError::invalid(
            "watch resume requires both after and anchor",
        ));
    }
    Ok(spec)
}

fn wire_request(name: &str, fields: &Fields) -> Value {
    if name == "session" || name == "sessions" {
        return json!({"cmd":"sessions"});
    }
    let mut req = fields.clone();
    if name == "attachments" {
        req.insert("cmd".into(), "messages".into());
    }
    if matches!(
        name,
        "ui" | "send"
            | "watch"
            | "result"
            | "config"
            | "commands"
            | "requests"
            | "respond"
            | "interrupt"
    ) {
        req.insert("cmd".into(), format!("rpc_{name}").into());
    }
    if matches!(name, "messages" | "history" | "files" | "attachments") {
        req.entry("limit").or_insert(100.into());
    }
    if name == "capture" {
        req.entry("lines").or_insert(2000.into());
    }
    Value::Object(req)
}

fn shape(name: &str, fields: &Fields, frame: &mut Value) -> Result<()> {
    match name {
        "sessions" | "session" => {
            let mut rows = frame
                .get_mut("sessions")
                .map(Value::take)
                .unwrap_or(json!([]));
            let list = rows
                .as_array_mut()
                .ok_or_else(|| LocalError::internal("invalid sessions response"))?;
            list.retain(|s| {
                ["id", "tool", "cwd"]
                    .iter()
                    .all(|key| fields.get(*key).is_none_or(|v| s.get(*key) == Some(v)))
            });
            if name == "session" {
                let item = list
                    .pop()
                    .ok_or_else(|| LocalError::not_found("session not found"))?;
                *frame = json!({"ok":true,"session":item});
            } else {
                frame["sessions"] = rows;
            }
        }
        "attachments" => media::list(frame),
        "history" | "messages" if frame.get(name).is_none() => frame[name] = json!([]),
        "ui" | "tools" | "files" | "workspaces" | "commands" | "config" | "requests" => {
            let value = frame["status"]
                .get_mut(name)
                .ok_or_else(|| LocalError::internal("missing response field"))?
                .take();
            *frame = json!({"ok":true,(name):value});
        }
        "result" => *frame = json!({"ok":true,"output":frame["status"]["output"]}),
        _ => {}
    }
    Ok(())
}

fn emit(out: &mut impl Write, value: &Value) -> Result<()> {
    writeln!(out, "{value}")
        .and_then(|()| out.flush())
        .map_err(|_| LocalError::internal("stdout closed"))
}

fn run(args: &[String], input: &mut impl Read, out: &mut impl Write) -> Result<bool> {
    if args.is_empty() || matches!(args[0].as_str(), "--help" | "-h" | "help") {
        usage(out, None)?;
        return Ok(true);
    }
    if args.len() == 2 && args[1] == "--help" && COMMANDS.iter().any(|c| c.name == args[0]) {
        usage(out, Some(&args[0]))?;
        return Ok(true);
    }
    let (mut path, mut fields) = parse(args, input)?;
    let spec = validate(&fields)?;
    if spec.name == "ui" && !fields.contains_key("id") {
        if [
            "DOCKLET_UI_SESSION",
            "DOCKLET_UI_BINDING",
            "DOCKLET_UI_SOCKET",
        ]
        .iter()
        .any(|k| std::env::var_os(k).is_some())
        {
            let sid = std::env::var("DOCKLET_UI_SESSION")
                .map_err(|_| LocalError::invalid("incomplete UI environment"))?;
            let binding = std::env::var("DOCKLET_UI_BINDING")
                .map_err(|_| LocalError::invalid("incomplete UI environment"))?;
            if sid.is_empty() || binding.is_empty() {
                return Err(LocalError::invalid("empty UI binding"));
            }
            fields.insert("id".into(), sid.into());
            fields.insert("conv".into(), binding.into());
            if !args
                .iter()
                .any(|a| a == "--socket" || a.starts_with("--socket="))
            {
                path = std::env::var_os("DOCKLET_UI_SOCKET")
                    .map(PathBuf::from)
                    .ok_or_else(|| LocalError::invalid("missing UI socket"))?;
            }
        } else {
            fields.insert("id".into(), "".into());
            fields.insert("conv".into(), "".into());
        }
    }
    if spec.name == "ui" && fields.remove("wait") == Some(Value::Bool(true)) {
        return ui::wait(&path, &fields, out);
    }
    if spec.name == "capabilities" {
        emit(out, &capabilities())?;
        return Ok(true);
    }
    if matches!(spec.name, "upload" | "download") {
        let result = if spec.name == "upload" {
            media::upload(&path, &fields)?
        } else {
            media::download(&path, &fields)?
        };
        emit(out, &result)?;
        return Ok(true);
    }
    if spec.name == "send" && fields.contains_key("file") {
        let saved = media::upload(&path, &fields)?;
        fields.remove("file");
        let text = fields["text"].as_str().unwrap_or_default().trim_end();
        fields.insert(
            "text".into(),
            format!(
                "{text}\n\n@{}",
                saved["rel_path"].as_str().unwrap_or_default()
            )
            .into(),
        );
    }
    let mut reader = client::connect(&path, &wire_request(spec.name, &fields))?;
    let mut first = true;
    loop {
        if !first && !client::wait_for_event(&reader)? {
            return Ok(true);
        }
        let Some(mut frame) = client::read_frame(&mut reader)? else {
            if first {
                return Err(LocalError::unavailable("bridge closed before response"));
            }
            return Ok(true);
        };
        let ok = frame
            .get("ok")
            .and_then(Value::as_bool)
            .ok_or_else(|| LocalError::internal("invalid bridge response"))?;
        if ok {
            shape(spec.name, &fields, &mut frame)?;
        } else if frame.get("code").is_none() {
            frame["code"] = "ERROR_CODE_UNAVAILABLE".into();
        }
        emit(out, &frame)?;
        if !ok || spec.name != "watch" {
            return Ok(ok);
        }
        first = false;
    }
}

/// 执行一次 Docklet 命令，错误和结果均写到输出流。返回值指示退出是否成功。
/// 输入至多 4 MiB，订阅逐帧输出至断开。
///
/// ```
/// let mut out = Vec::new();
/// assert!(sidekick_core::cli::run_control(&["capabilities".into()], &mut std::io::empty(), &mut out));
/// ```
pub fn run_control(args: &[String], input: &mut impl Read, out: &mut impl Write) -> bool {
    match run(args, input, out) {
        Ok(ok) => ok,
        Err(error) => {
            let _ = emit(
                out,
                &json!({"ok":false,"code":error_code_name(error.code()),"error":error.message()}),
            );
            false
        }
    }
}
