//! 命令能力（斜杠命令目录），对照基线 `internal/runtime/commands.go`。
//!
//! Agent 会主动「声明」自己支持的斜杠命令（Claude 的 initialize 响应、Pi 的
//! `available_commands_update`、ACP 的 `available_commands_update`）。声明是**整体
//! 替换**：新声明为空时旧目录也要清空，避免客户端看到已失效的命令。
//!
//! 校验规则与基线一致：去掉前导 `/`、去空白后必须非空且不含空白字符。

use std::sync::Mutex;

use serde_json::Value;

use crate::frames::{SlashCommand, SlashCommandSource};

/// 一条命令声明（三种 Provider 的字段名不同，由解析函数归一）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandSpec {
    /// 命令名（可带前导 `/`）。
    pub name: String,
    /// 描述。
    pub description: String,
    /// 参数提示（`argumentHint`）。
    pub argument_hint: String,
    /// 结构化输入提示（`input.hint`），优先于 `argumentHint`。
    pub input_hint: String,
}

impl CommandSpec {
    /// 从 JSON 数组里解析声明（兼容 `argumentHint` 与 `input.hint`）。
    pub fn parse_list(value: &Value) -> Vec<Self> {
        let Some(items) = value.as_array() else {
            return Vec::new();
        };
        items
            .iter()
            .map(|item| Self {
                name: string_field(item, "name"),
                description: string_field(item, "description"),
                argument_hint: string_field(item, "argumentHint"),
                input_hint: item
                    .get("input")
                    .map(|input| string_field(input, "hint"))
                    .unwrap_or_default(),
            })
            .collect()
    }
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// 把声明列表转成协议命令列表（`source` 固定为 PLUGIN，与基线一致）。
pub fn to_slash_commands(specs: &[CommandSpec]) -> Vec<SlashCommand> {
    let mut commands = Vec::with_capacity(specs.len());
    for spec in specs {
        let name = spec.name.trim().trim_start_matches('/').trim();
        if name.is_empty()
            || name
                .chars()
                .any(|ch| matches!(ch, ' ' | '\t' | '\r' | '\n'))
        {
            continue;
        }
        let hint = if spec.input_hint.is_empty() {
            spec.argument_hint.clone()
        } else {
            spec.input_hint.clone()
        };
        commands.push(SlashCommand {
            name: name.to_owned(),
            description: spec.description.clone(),
            args_hint: hint,
            source: SlashCommandSource::Plugin,
        });
    }
    commands
}

/// 命令目录：Agent 声明一次就整体替换一次。
#[derive(Debug, Default)]
pub struct CommandCatalog {
    commands: Mutex<Vec<SlashCommand>>,
}

impl CommandCatalog {
    /// 创建空目录。
    pub fn new() -> Self {
        Self::default()
    }

    /// 用新声明整体替换目录（空声明会清空）。
    pub fn replace(&self, specs: &[CommandSpec]) {
        let commands = to_slash_commands(specs);
        let mut guard = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = commands;
    }

    /// 用 JSON 数组整体替换（ACP/Pi 的通知都是这个形状）。
    pub fn replace_from_json(&self, value: &Value) {
        self.replace(&CommandSpec::parse_list(value));
    }

    /// 当前目录快照。
    pub fn snapshot(&self) -> Vec<SlashCommand> {
        self.commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 命令数量。
    pub fn len(&self) -> usize {
        self.commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
