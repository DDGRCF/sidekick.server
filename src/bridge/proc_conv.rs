//! 根据平台提供的打开文件列表匹配会话，不解析平台目录。
use crate::platform::process;

/// 最多遍历的进程数。
pub const MAX_DESCENDANTS: usize = 16;

/// 从 root pid 及其后代里反查对话 id。
pub fn resolve_conv_id_from_pid(tool: &str, root_pid: i32) -> String {
    if root_pid <= 0 {
        return String::new();
    }
    for pid in collect_descendant_pids(root_pid, MAX_DESCENDANTS) {
        for target in process::open_files(pid) {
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
    process::descendants(root_pid, max_count)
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

/// 平台能否提供指定进程的元数据。
pub fn proc_path_exists(pid: i32) -> bool {
    process::exists(pid)
}
