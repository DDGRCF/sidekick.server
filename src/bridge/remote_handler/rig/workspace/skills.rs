//! 仅发现工作区 skills/ 下的说明文件。目录名是唯一标识，文档不能重定向读取路径。
use super::{
    Dir, FileType, INVALID, Result, Value, allowed, directory, json, read_text, text_page,
};
use crate::frames::RigSkill;

fn valid(name: &str) -> bool {
    allowed(name) && name.trim() == name && name.len() <= 128
}

fn document(root: &str, name: &str) -> Result<String> {
    if !valid(name) {
        return Err(INVALID);
    }
    let doc = read_text(root, &format!("skills/{name}/SKILL.md"))?;
    if doc.trim().is_empty() {
        return Err("empty skill");
    }
    Ok(doc)
}

/// 读取项目技能的一页。偏移以 UTF-8 字节计，返回与普通文件读取相同的续读标记。
pub(crate) fn page(root: &str, name: &str, offset: usize) -> Result<Value> {
    text_page(&document(root, name)?, offset)
}

// 只展示闭合前言中的单行 description。没有可展示说明的文档仍可按目录名使用。
fn description(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return String::new();
    }
    let mut hint = "";
    for line in lines.take(64) {
        if line == "---" {
            return hint.chars().filter(|c| !c.is_control()).take(160).collect();
        }
        if let Some(value) = line.strip_prefix("description:") {
            let value = value.trim();
            if !value.starts_with(['|', '>']) {
                hint = value.trim_matches(['\'', '"']);
            }
        }
    }
    String::new()
}

/// 手机和模型共用同一组按目录名排序的短说明，不保留正文。
#[derive(Default)]
pub(crate) struct Catalog {
    pub(crate) entries: Vec<RigSkill>,
    truncated: bool,
}

impl Catalog {
    /// 有界扫描当前项目。缺少技能目录或无法打开时返回空目录。
    pub(crate) fn discover(root: &str) -> Self {
        let Ok(dir) = directory(root, "skills") else {
            return Self::default();
        };
        let Ok(entries) = Dir::read_from(&dir) else {
            return Self::default();
        };
        let mut catalog = Self::default();
        let mut names = Vec::new();
        for (i, entry) in entries.enumerate() {
            if i >= 1500 {
                catalog.truncated = true;
                break;
            }
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if entry.file_type() == FileType::Directory && valid(name) {
                names.push(name.to_owned());
            }
        }
        names.sort_unstable();
        let mut bytes = 0;
        for (index, name) in names.into_iter().enumerate() {
            if index >= 96 || catalog.entries.len() == 48 || bytes >= 4 * 1024 * 1024 {
                catalog.truncated = true;
                break;
            }
            let Ok(doc) = document(root, &name) else {
                continue;
            };
            bytes += doc.len();
            let description = description(&doc[..doc.floor_char_boundary(8192.min(doc.len()))]);
            catalog.entries.push(RigSkill { name, description });
        }
        catalog
    }

    /// 规划阶段只带简短索引。需要时模型可再次列出目录，并按字节偏移加载正文。
    pub(crate) fn view(&self, preview: bool) -> Value {
        let mut matches = Vec::new();
        let mut bytes = 0;
        for entry in &self.entries {
            bytes += entry.name.len() + entry.description.len();
            if preview && bytes > 2048 {
                break;
            }
            let mut item = json!({"name":entry.name, "description":entry.description});
            if !preview {
                item["path"] = json!(format!("skills/{}", entry.name));
                item["directory"] = json!(true);
            }
            matches.push(item);
        }
        json!({"matches":matches, "truncated": self.truncated || matches.len() < self.entries.len()})
    }
}
