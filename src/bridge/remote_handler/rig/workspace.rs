//! 工作区工具。目录逐段以 NOFOLLOW 打开，写入先生成计划，审批后复核源文件再同目录替换。
pub(super) mod skills;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "outside workspace or protected path";
const STALE: &str = "file changed; read again before editing";
const LIMIT: u64 = 512 * 1024;

fn allowed(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    !n.is_empty()
        && !n.starts_with('.')
        && !n.contains(['/', '\\'])
        && !n.chars().any(char::is_control)
        && !matches!(
            n.as_str(),
            "node_modules"
                | "target"
                | "build"
                | "dist"
                | "vendor"
                | "id_rsa"
                | "id_ed25519"
                | "auth.json"
                | "id_ecdsa"
                | "id_dsa"
        )
        && ![
            "credential",
            "secret",
            "password",
            "private_key",
            "access_token",
        ]
        .iter()
        .any(|s| n.contains(s))
        && ![".pem", ".key", ".p12", ".keystore", ".jks", ".env"]
            .iter()
            .any(|s| n.ends_with(s))
}

fn directory(root: &str, path: &str) -> Result<File> {
    if !Path::new(root).is_absolute()
        || matches!(root.trim_end_matches('/'), "" | "/dev" | "/proc" | "/sys")
        || path.len() > 768
    {
        return Err(INVALID);
    }
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = fs::open(root, flags, Mode::empty()).map_err(|_| INVALID)?;
    if !matches!(path, "" | ".") {
        for part in path.split('/') {
            if !allowed(part) {
                return Err(INVALID);
            }
            dir = fs::openat(&dir, part, flags, Mode::empty()).map_err(|_| INVALID)?;
        }
    }
    Ok(dir.into())
}

fn parent<'a>(root: &str, path: &'a str) -> Result<(File, &'a str)> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if path.starts_with('/') || path.len() > 768 || !allowed(name) {
        return Err(INVALID);
    }
    Ok((directory(root, dir)?, name))
}

#[derive(PartialEq)]
struct Source {
    text: String,
    mode: u32,
    ino: u64,
}

fn source(parent: &File, name: &str) -> Result<Option<Source>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file: File = match fs::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => fd.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(INVALID),
    };
    let meta = file.metadata().map_err(|_| INVALID)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT {
        return Err("requires single-link regular file <=512KiB");
    }
    let mut text = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|_| "not UTF-8")?;
    if text.len() as u64 > LIMIT || text.contains('\0') {
        return Err("binary or too large");
    }
    Ok(Some(Source {
        text,
        mode: meta.mode() & 0o777,
        ino: meta.ino(),
    }))
}

pub(super) fn read_text(root: &str, path: &str) -> Result<String> {
    let (dir, name) = parent(root, path)?;
    Ok(source(&dir, name)?.ok_or("file not found")?.text)
}

pub(super) fn read(root: &str, path: &str, offset: usize) -> Result<Value> {
    text_page(&read_text(root, path)?, offset)
}

fn text_page(data: &str, offset: usize) -> Result<Value> {
    let slice = data.get(offset..).ok_or("invalid byte offset")?;
    let end = slice.floor_char_boundary(8192.min(slice.len()));
    let next = offset + end;
    Ok(
        json!({"text": &slice[..end],"bytes":data.len(),"next_offset":(next<data.len()).then_some(next)}),
    )
}

pub(super) fn browse(root: &str, path: &str, needle: Option<&str>, content: bool) -> Result<Value> {
    let query = needle.unwrap_or("");
    if needle.is_some() && (query.trim().is_empty() || query.len() > 256) {
        return Err("invalid search term");
    }
    let mut queue = std::collections::VecDeque::from([(path.to_owned(), directory(root, path)?)]);
    let mut hits = Vec::new();
    let mut scanned = 0;
    let mut bytes = 0;
    let mut truncated = false;
    'walk: while let Some((base, dir)) = queue.pop_front() {
        for entry in Dir::read_from(&dir).map_err(|_| INVALID)? {
            scanned += 1;
            if scanned > 1500 || hits.len() >= 48 || bytes > 4 * 1024 * 1024 {
                truncated = true;
                break 'walk;
            }
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !allowed(name) {
                continue;
            }
            let full = if matches!(base.as_str(), "" | ".") {
                name.to_owned()
            } else {
                format!("{base}/{name}")
            };
            if full.len() > 768 {
                continue;
            }
            let kind = entry.file_type();
            if !matches!(kind, FileType::Directory | FileType::RegularFile) {
                continue;
            }
            let folder = kind == FileType::Directory;
            if folder && needle.is_some() {
                if queue.len() >= 64 {
                    truncated = true;
                } else if let Ok(child) = directory(root, &full) {
                    queue.push_back((full.clone(), child));
                }
            }
            if !content {
                if name.contains(query) {
                    hits.push(json!({"path":full,"directory":folder}));
                }
            } else if !folder && let Ok(Some(data)) = source(&dir, name) {
                bytes += data.text.len();
                for (i, line) in data.text.lines().enumerate() {
                    if line.contains(query) {
                        hits.push(json!({"path":full,"line":i+1,"text":line.chars().take(220).collect::<String>()}));
                        if hits.len() >= 32 {
                            truncated = true;
                            break 'walk;
                        }
                    }
                }
            }
        }
    }
    Ok(json!({"matches":hits,"truncated":truncated}))
}

pub(super) struct Change {
    path: String,
    before: Option<Source>,
    after: String,
    pub(super) preview: String,
}

impl Change {
    pub(super) fn prepare(root: &str, path: &str, old: Option<&str>, new: &str) -> Result<Self> {
        if new.len() > 32768
            || new.contains('\0')
            || old.is_some_and(|v| v.is_empty() || v.len() > 16384)
        {
            return Err("invalid edit");
        }
        let (dir, name) = parent(root, path)?;
        let before = source(&dir, name)?;
        let prior = before.as_ref().map_or("", |v| &v.text);
        let (after, removed) = if let Some(needle) = old {
            if !prior.contains(needle) || prior.find(needle) != prior.rfind(needle) {
                return Err("old text must match exactly once");
            }
            (prior.replacen(needle, new, 1), needle)
        } else {
            if prior.len() > 16384 {
                return Err("use edit for existing large files");
            }
            (new.to_owned(), prior)
        };
        if after.len() as u64 > LIMIT || (after == prior && before.is_some()) {
            return Err("unchanged or too large");
        }
        let preview = format!(
            "{path}\n\n- {}\n+ {}",
            removed.replace('\n', "\n- "),
            new.replace('\n', "\n+ ")
        );
        Ok(Self {
            path: path.into(),
            before,
            after,
            preview,
        })
    }

    pub(super) fn apply(self, root: &str) -> Result<Value> {
        let (dir, name) = parent(root, &self.path)?;
        let temp = format!(".rig-{}.tmp", crate::bridge::service::random_instance_hex());
        let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC;
        let staged = File::from(
            fs::openat(&dir, temp.as_str(), flags, Mode::from_raw_mode(0o600))
                .map_err(|_| "staging failed")?,
        );
        let publish = || -> Result<Value> {
            (&staged)
                .write_all(self.after.as_bytes())
                .map_err(|_| "write failed")?;
            if let Some(before) = &self.before {
                fs::fchmod(&staged, Mode::from_raw_mode(before.mode))
                    .map_err(|_| "permissions failed")?;
            }
            staged.sync_all().map_err(|_| "sync failed")?;
            if source(&dir, name)? != self.before {
                return Err(STALE);
            }
            if self.before.is_some() {
                fs::renameat(&dir, temp.as_str(), &dir, name).map_err(|_| "replace failed")?;
            } else {
                fs::linkat(&dir, temp.as_str(), &dir, name, AtFlags::empty()).map_err(|_| STALE)?;
            }
            Ok(json!({"written":self.after.len(),"path":self.path}))
        };
        let result = publish();
        let _ = fs::unlinkat(&dir, temp.as_str(), AtFlags::empty());
        result
    }
}

pub(super) fn check_path(root: &str, path: &str) -> Result<()> {
    let (dir, name) = parent(root, path)?;
    source(&dir, name).map(|_| ())
}
