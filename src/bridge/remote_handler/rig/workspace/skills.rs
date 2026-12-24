//! 合并项目、Rig 专用和用户通用技能。目录名是唯一标识，文档不能重定向读取路径。
use super::{
    Dir, FileType, INVALID, Result, Value, allowed, directory, json, read_text, text_page,
};
use crate::frames::RigSkill;

// 只初始化 Rig 自己的技能目录。不可写或已有同名链接时，其它来源仍可用。
pub(in crate::bridge::remote_handler::rig) fn initialize(home: &str) -> Result<()> {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    use std::os::unix::fs::MetadataExt;

    let mut parent = directory(home, "")?;
    for name in [".rig", "skills"] {
        match mkdirat(&parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(_) => return Err(INVALID),
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        parent = openat(&parent, name, flags, Mode::empty())
            .map_err(|_| INVALID)?
            .into();
        let meta = parent.metadata().map_err(|_| INVALID)?;
        if meta.uid() != crate::current_uid() || meta.mode() & 0o022 != 0 {
            return Err(INVALID);
        }
    }
    Ok(())
}

// 第一个字段是对外展示的逻辑位置。隐藏目录只能作为固定的根，普通文件工具仍不能进入。
fn sources(project: &str, home: &str) -> impl Iterator<Item = (&'static str, String)> {
    let personal =
        std::path::Path::new(home).is_absolute() && !home.trim_end_matches('/').is_empty();
    std::iter::once(("skills", project.to_owned())).chain(
        [("~/.rig/skills", ".rig"), ("~/.agents/skills", ".agents")]
            .into_iter()
            .filter(move |_| personal)
            .map(move |(label, dir)| (label, format!("{home}/{dir}"))),
    )
}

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

/// 读取最高优先级可用技能的一页。偏移以 UTF-8 字节计，返回与普通文件读取相同的续读标记。
pub(crate) fn page(root: &str, home: &str, name: &str, offset: usize) -> Result<Value> {
    let text = sources(root, home)
        .find_map(|(_, base)| document(&base, name).ok())
        .ok_or(INVALID)?;
    text_page(&text, offset)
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

/// 按来源优先级和目录名排序。只保留逻辑位置和简介，正文按需读取。
#[derive(Default)]
pub(crate) struct Catalog {
    entries: Vec<(&'static str, RigSkill)>,
    truncated: bool,
}

impl Catalog {
    /// 所有来源共用扫描、候选、文档大小和条目预算。
    pub(crate) fn discover(root: &str, home: &str) -> Self {
        let mut catalog = Self::default();
        let mut scanned = 0;
        let mut checked = 0;
        let mut bytes = 0;
        for (label, base) in sources(root, home) {
            let Ok(dir) = directory(&base, "skills") else {
                continue;
            };
            let Ok(entries) = Dir::read_from(&dir) else {
                continue;
            };
            let mut names = Vec::new();
            for entry in entries {
                if scanned >= 1500 {
                    catalog.truncated = true;
                    break;
                }
                scanned += 1;
                let Ok(entry) = entry else { continue };
                let Ok(name) = entry.file_name().to_str() else {
                    continue;
                };
                if entry.file_type() == FileType::Directory && valid(name) {
                    names.push(name.to_owned());
                }
            }
            names.sort_unstable();
            for name in names {
                if catalog.entries.iter().any(|(_, entry)| entry.name == name) {
                    continue;
                }
                if checked >= 96 || catalog.entries.len() == 48 || bytes >= 4 * 1024 * 1024 {
                    catalog.truncated = true;
                    return catalog;
                }
                checked += 1;
                let Ok(doc) = document(&base, &name) else {
                    continue;
                };
                bytes += doc.len();
                let description = description(&doc[..doc.floor_char_boundary(8192.min(doc.len()))]);
                catalog
                    .entries
                    .push((label, RigSkill { name, description }));
            }
            if catalog.truncated {
                break;
            }
        }
        catalog
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn into_skills(self) -> Vec<RigSkill> {
        self.entries.into_iter().map(|(_, skill)| skill).collect()
    }

    /// 规划阶段只带简短索引。需要时模型可再次列出目录，并按字节偏移加载正文。
    pub(crate) fn view(&self, preview: bool) -> Value {
        let mut matches = Vec::new();
        let mut bytes = 0;
        for (label, entry) in &self.entries {
            bytes += entry.name.len() + entry.description.len();
            if preview && bytes > 2048 {
                break;
            }
            let mut item = json!({"name":entry.name, "description":entry.description});
            if !preview {
                item["path"] = json!(format!("{label}/{}", entry.name));
                item["directory"] = json!(true);
            }
            matches.push(item);
        }
        json!({"matches":matches, "truncated": self.truncated || matches.len() < self.entries.len()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn initialization_only_creates_rig_directories_and_refuses_links() -> TestResult {
        use std::os::unix::fs::MetadataExt;
        let temp = std::env::temp_dir().join(format!(
            "rig-init-{}",
            crate::bridge::service::random_instance_hex()
        ));
        fs::create_dir(&temp)?;
        let user = temp.to_str().ok_or("home")?;
        initialize(user)?;
        let dir = temp.join(".rig/skills");
        assert_eq!(dir.metadata()?.mode() & 0o777, 0o700);
        assert!(!temp.join(".agents").exists());
        fs::write(dir.join("existing"), "kept")?;
        initialize(user)?;
        assert_eq!(fs::read_to_string(dir.join("existing"))?, "kept");
        fs::rename(temp.join(".rig"), temp.join("saved"))?;
        symlink(&temp, temp.join(".rig"))?;
        assert!(initialize(user).is_err());
        assert!(!temp.join("skills").exists());
        assert!(initialize("").is_err());
        fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn project_rig_and_shared_skills_follow_one_precedence_order() -> TestResult {
        let temp = std::env::temp_dir().join(format!(
            "rig-skills-{}",
            crate::bridge::service::random_instance_hex()
        ));
        let project = temp.join("project");
        let home = temp.join("home");
        let root = project.to_str().ok_or("project")?;
        let user = home.to_str().ok_or("home")?;
        for (base, label, names) in [
            (project.clone(), "project", vec!["same"]),
            (home.join(".rig"), "rig", vec!["same", "local"]),
            (
                home.join(".agents"),
                "shared",
                vec!["same", "local", "common"],
            ),
        ] {
            for name in names {
                let path = base.join("skills").join(name);
                fs::create_dir_all(&path)?;
                fs::write(
                    path.join("SKILL.md"),
                    format!("---\ndescription: {label}\n---\nbody-{label}"),
                )?;
            }
        }
        let shared = home.join(".agents/skills");
        symlink(shared.join("common"), shared.join("alias"))?;
        fs::create_dir(shared.join("link"))?;
        symlink(shared.join("common/SKILL.md"), shared.join("link/SKILL.md"))?;
        let catalog = Catalog::discover(root, user);
        let preview = catalog.view(true);
        assert_eq!(preview["matches"].as_array().ok_or("matches")?.len(), 3);
        assert!(!preview.to_string().contains("body-"));
        assert!(!catalog.view(false).to_string().contains(user));
        for (name, label) in [("same", "project"), ("local", "rig"), ("common", "shared")] {
            let entry = preview["matches"]
                .as_array()
                .ok_or("matches")?
                .iter()
                .find(|item| item["name"] == name)
                .ok_or("missing")?;
            assert_eq!(entry["description"], label);
            let first_page = page(root, user, name, 0)?;
            assert!(
                first_page["text"]
                    .as_str()
                    .ok_or("text")?
                    .ends_with(&format!("body-{label}"))
            );
        }
        for name in ["alias", "link", "../common", ".agents", "/etc", "a/b"] {
            assert!(page(root, user, name, 0).is_err());
        }
        fs::remove_dir_all(project.join("skills"))?;
        assert!(
            page(root, user, "same", 0)?["text"]
                .as_str()
                .ok_or("rig")?
                .ends_with("body-rig")
        );
        fs::remove_dir_all(home.join(".rig"))?;
        symlink(&project, home.join(".rig"))?;
        assert_eq!(
            Catalog::discover(root, user).view(false)["matches"]
                .as_array()
                .ok_or("list")?
                .len(),
            3
        );
        assert!(
            page(root, user, "same", 0)?["text"]
                .as_str()
                .ok_or("shared")?
                .ends_with("body-shared")
        );
        assert!(Catalog::discover(root, "").entries.is_empty());
        fs::remove_dir_all(temp)?;
        Ok(())
    }
}
