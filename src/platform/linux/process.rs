//! Linux 进程元数据。读取失败只跳过对应进程或描述符。
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

const ROOT: &str = "/proc";

pub(crate) fn cwd(pid: i64) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    fs::read_link(Path::new(ROOT).join(pid.to_string()).join("cwd")).ok()
}

pub(crate) fn exists(pid: i32) -> bool {
    pid > 0 && Path::new(ROOT).join(pid.to_string()).exists()
}

pub(crate) fn open_files(pid: i32) -> impl Iterator<Item = PathBuf> {
    files(Path::new(ROOT), pid)
}

fn files(root: &Path, pid: i32) -> impl Iterator<Item = PathBuf> {
    let entries = if pid > 0 {
        fs::read_dir(root.join(pid.to_string()).join("fd")).ok()
    } else {
        None
    };
    entries
        .into_iter()
        .flatten()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
}

pub(crate) fn descendants(pid: i32, limit: usize) -> Vec<i32> {
    walk(Path::new(ROOT), pid, limit)
}

fn walk(root: &Path, root_pid: i32, max_count: usize) -> Vec<i32> {
    if root_pid <= 0 || max_count == 0 {
        return Vec::new();
    }
    let mut seen: BTreeSet<i32> = BTreeSet::from([root_pid]);
    let mut queue: Vec<i32> = vec![root_pid];
    let mut index = 0;
    while index < queue.len() && queue.len() < max_count {
        let pid = queue[index];
        index += 1;
        let dir = root.join(pid.to_string());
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_walk_handles_cycles_and_vanished_entries() -> std::io::Result<()> {
        let root = std::env::temp_dir().join(format!("docklet-proc-{}", std::process::id()));
        fs::create_dir(&root)?;
        fs::create_dir_all(root.join("1/task/1"))?;
        fs::write(root.join("1/task/1/children"), "1 2 2 bad -1 3")?;
        fs::create_dir_all(root.join("2/task/2"))?;
        fs::write(root.join("2/task/2/children"), "1 4")?;
        fs::create_dir_all(root.join("2/fd"))?;
        std::os::unix::fs::symlink("mock.jsonl", root.join("2/fd/7"))?;
        assert_eq!(walk(&root, 1, 3), [1, 2, 3]);
        assert_eq!(walk(&root, 1, 9), [1, 2, 3, 4]);
        assert_eq!(
            files(&root, 2).collect::<Vec<_>>(),
            [PathBuf::from("mock.jsonl")]
        );
        assert!(files(&root, 3).next().is_none());
        assert!(cwd(0).is_none());
        fs::remove_dir_all(root)
    }
}
