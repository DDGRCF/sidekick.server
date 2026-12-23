//! 从进程文件描述符反查对话 id（对照基线 `proc_conv.go`）。
//!
//! 续接（resume）或未绑定的 mux 会话没有结构化元数据可读，但它打开的文件
//! 描述符会指向 Provider 的原生会话文件；扫一遍 `/proc/<pid>/fd` 比全量历史
//! 索引便宜得多。

use crate::platform::process_dir;
use std::collections::BTreeSet;

/// 最多遍历的进程数。
pub const MAX_DESCENDANTS: usize = 16;

/// 从 root pid 及其后代里反查对话 id。
pub fn resolve_conv_id_from_pid(tool: &str, root_pid: i32) -> String {
    if root_pid <= 0 {
        return String::new();
    }
    for pid in collect_descendant_pids(root_pid, MAX_DESCENDANTS) {
        let Some(dir) = process_dir(pid.into()) else {
            break;
        };
        let fd_dir = dir.join("fd");
        let Ok(entries) = std::fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let id = extract_conv_id_from_fd_path(tool, &target.to_string_lossy());
            if !id.is_empty() {
                return id;
            }
        }
    }
    String::new()
}

/// 广度优先收集 root 的后代 pid（含自身，最多 `max_count` 个）。
pub fn collect_descendant_pids(root_pid: i32, max_count: usize) -> Vec<i32> {
    if root_pid <= 0 || max_count == 0 {
        return Vec::new();
    }
    let mut seen: BTreeSet<i32> = BTreeSet::from([root_pid]);
    let mut queue: Vec<i32> = vec![root_pid];
    let mut index = 0;
    while index < queue.len() && queue.len() < max_count {
        let pid = queue[index];
        index += 1;
        let Some(dir) = process_dir(pid.into()) else {
            break;
        };
        let task_dir = dir.join("task");
        let Ok(tasks) = std::fs::read_dir(&task_dir) else {
            continue;
        };
        for task in tasks.flatten() {
            let children_path = task_dir.join(task.file_name()).join("children");
            let Ok(raw) = std::fs::read_to_string(&children_path) else {
                continue;
            };
            for field in raw.split_whitespace() {
                let Ok(child) = field.parse::<i32>() else {
                    continue;
                };
                if child <= 0 || seen.contains(&child) {
                    continue;
                }
                seen.insert(child);
                queue.push(child);
                if queue.len() >= max_count {
                    return queue;
                }
            }
        }
    }
    queue
}

/// 从文件描述符目标路径推出对话 id。
pub fn extract_conv_id_from_fd_path(tool: &str, target: &str) -> String {
    let norm = tool.trim().to_lowercase();
    let cleaned = target
        .trim()
        .trim_end_matches(" (deleted)")
        .replace('\\', "/");
    match norm.as_str() {
        "antigravity" | "agy" => {
            if cleaned.contains("/.gemini/antigravity-cli/conversations/") {
                let base = file_name(&cleaned);
                for suffix in [".db-wal", ".db-shm", ".db"] {
                    if let Some(id) = base.strip_suffix(suffix)
                        && is_safe_conv_token(id)
                    {
                        return id.to_owned();
                    }
                }
            }
            if cleaned.contains("/.gemini/antigravity-cli/presence/") && cleaned.ends_with(".lock")
            {
                let base = file_name(&cleaned);
                if let Some(id) = base.strip_suffix(".lock")
                    && is_safe_conv_token(id)
                {
                    return id.to_owned();
                }
            }
            String::new()
        }
        "pi" => extract_underscore_jsonl_id(&cleaned, "/.pi/agent/sessions/"),
        "omp" => extract_underscore_jsonl_id(&cleaned, "/.omp/agent/sessions/"),
        "grok" => {
            if let Some(index) = cleaned.find("/.grok/sessions/") {
                let relative = &cleaned[index + "/.grok/sessions/".len()..];
                let parts: Vec<&str> = relative.split('/').collect();
                if parts.len() >= 2 && is_safe_conv_token(parts[1]) {
                    return parts[1].to_owned();
                }
            }
            String::new()
        }
        "claude" => {
            if cleaned.contains("/.claude/projects/") && cleaned.ends_with(".jsonl") {
                let base = file_name(&cleaned);
                if let Some(stem) = base.strip_suffix(".jsonl")
                    && is_safe_conv_token(stem)
                {
                    return stem.to_owned();
                }
            }
            String::new()
        }
        "codex" => {
            if cleaned.contains("/.codex/sessions/") && cleaned.ends_with(".jsonl") {
                let base = file_name(&cleaned);
                if let Some(stem) = base.strip_suffix(".jsonl") {
                    // Codex rollout 文件名以 36 字符 UUID 结尾。
                    if stem.len() > 36 {
                        let tail = &stem[stem.len() - 36..];
                        if tail.matches('-').count() == 4 && is_safe_conv_token(tail) {
                            return tail.to_owned();
                        }
                    }
                    if is_safe_conv_token(stem) {
                        return stem.to_owned();
                    }
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or("")
}

fn extract_underscore_jsonl_id(cleaned: &str, dir_marker: &str) -> String {
    if cleaned.contains(dir_marker) && cleaned.ends_with(".jsonl") {
        let base = file_name(cleaned);
        let mut stem = base.trim_end_matches(".jsonl").to_owned();
        if let Some(index) = stem.rfind('_')
            && index + 1 < stem.len()
        {
            stem = stem[index + 1..].to_owned();
        }
        if is_safe_conv_token(&stem) {
            return stem;
        }
    }
    String::new()
}

/// 对话 id 是否可以安全用作路径/日志片段。
pub fn is_safe_conv_token(id: &str) -> bool {
    if id.is_empty() || id == "." || id == ".." {
        return false;
    }
    !id.contains('/') && !id.contains('\\') && !id.contains(' ')
}

/// 便于测试：判断路径是否存在（`/proc` 只读探测）。
pub fn proc_path_exists(pid: i32) -> bool {
    process_dir(pid.into()).is_some_and(|dir| dir.exists())
}
