//! 手机选择的「默认模型/思考级别」持久化（对照基线 `agent_defaults.go`）。
//!
//! 刻意用一个普通 JSON 文件而不是数据库：数据只有几条用户偏好，必须跨重启
//! 存活，且**绝不能**改动 Agent 自己的桌面配置。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::frames::AgentDefault;

/// 每个工具一条偏好；落盘文件名固定。
pub const FILE_NAME: &str = "agent-defaults.json";

/// JSON 偏好存储。
pub struct AgentDefaultStore {
    path: PathBuf,
    data: BTreeMap<String, AgentDefault>,
}

impl AgentDefaultStore {
    /// 空存储（不读磁盘；写入仍落 `state_dir`）。
    pub fn empty(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join(FILE_NAME),
            data: BTreeMap::new(),
        }
    }

    /// 打状态目录里的 `agent-defaults.json`；文件不存在即空存储。
    ///
    /// # Errors
    /// 文件存在但读不了或不是合法 JSON 时返回错误描述。
    pub fn new(state_dir: &Path) -> Result<Self, String> {
        let path = state_dir.join(FILE_NAME);
        let mut store = Self {
            path,
            data: BTreeMap::new(),
        };
        let raw = match std::fs::read_to_string(&store.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(error) => return Err(format!("read agent defaults: {error}")),
        };
        if raw.trim().is_empty() {
            return Ok(store);
        }
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("decode agent defaults: {error}"))?;
        let Value::Object(entries) = parsed else {
            return Err("decode agent defaults: 不是 JSON 对象".to_owned());
        };
        // 基线用 `encoding/json` 直接序列化 protobuf 结构体，键名是 Go 字段名
        // （`Tool`/`Model`/`ThinkingLevel`）；这里同时接受小写写法。
        let read = |value: &Value, keys: [&str; 2]| -> String {
            keys.iter()
                .find_map(|key| value.get(*key).and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_owned()
        };
        for (tool, value) in entries {
            let model = read(&value, ["Model", "model"]);
            let thinking_level = read(&value, ["ThinkingLevel", "thinking_level"]);
            let stored_tool = read(&value, ["Tool", "tool"]);
            store.data.insert(
                tool.clone(),
                AgentDefault {
                    tool: if stored_tool.is_empty() {
                        tool.clone()
                    } else {
                        stored_tool
                    },
                    model,
                    thinking_level,
                },
            );
        }
        Ok(store)
    }

    /// 落盘路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读某工具的偏好（副本）。
    pub fn get(&self, tool: &str) -> Option<AgentDefault> {
        self.data.get(tool).cloned()
    }

    /// 写入偏好并落盘；失败时回滚内存状态。
    ///
    /// # Errors
    /// 落盘失败时返回错误描述。
    pub fn set(
        &mut self,
        tool: &str,
        model: &str,
        thinking_level: &str,
    ) -> Result<AgentDefault, String> {
        let next = AgentDefault {
            tool: tool.to_owned(),
            model: model.trim().to_owned(),
            thinking_level: thinking_level.trim().to_owned(),
        };
        let previous = self.data.insert(tool.to_owned(), next.clone());
        if let Err(error) = self.save() {
            match previous {
                Some(old) => {
                    self.data.insert(tool.to_owned(), old);
                }
                None => {
                    self.data.remove(tool);
                }
            }
            return Err(error);
        }
        Ok(next)
    }

    /// 删除偏好并落盘；失败时回滚。
    ///
    /// # Errors
    /// 落盘失败时返回错误描述。
    pub fn clear(&mut self, tool: &str) -> Result<(), String> {
        let previous = self.data.remove(tool);
        if let Err(error) = self.save() {
            if let Some(old) = previous {
                self.data.insert(tool.to_owned(), old);
            }
            return Err(error);
        }
        Ok(())
    }

    /// 当前全部条目（诊断用）。
    pub fn snapshot(&self) -> BTreeMap<String, AgentDefault> {
        self.data.clone()
    }

    /// 序列化 + 原子落盘（目录 0700，文件 0600）。
    fn save(&self) -> Result<(), String> {
        let mut entries = serde_json::Map::new();
        for (tool, default) in &self.data {
            let mut entry = serde_json::Map::new();
            entry.insert("Tool".to_owned(), Value::String(default.tool.clone()));
            entry.insert("Model".to_owned(), Value::String(default.model.clone()));
            entry.insert(
                "ThinkingLevel".to_owned(),
                Value::String(default.thinking_level.clone()),
            );
            entries.insert(tool.clone(), Value::Object(entry));
        }
        let mut raw = serde_json::to_string_pretty(&Value::Object(entries))
            .map_err(|error| format!("encode agent defaults: {error}"))?;
        raw.push('\n');

        let dir = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("create agent defaults dir: {error}"))?;
        let temp = dir.join(format!(
            ".agent-defaults-{}-{}.tmp",
            std::process::id(),
            self.data.len()
        ));
        write_private(&temp, &raw)?;
        std::fs::rename(&temp, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("replace agent defaults: {error}")
        })
    }
}

fn write_private(path: &Path, body: &str) -> Result<(), String> {
    let mut file = std::fs::File::create(path)
        .map_err(|error| format!("create agent defaults temp: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| error.to_string())?;
    }
    file.write_all(body.as_bytes())
        .map_err(|error| format!("write agent defaults: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("sync agent defaults: {error}"))?;
    Ok(())
}
