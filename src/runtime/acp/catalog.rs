//! OpenCode 本地模型目录。只保留精确 provider/model 的窗口，不联网也不匹配别名。
use serde::Deserialize;
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

#[derive(Deserialize)]
struct Provider {
    #[serde(default)]
    models: HashMap<String, Model>,
}
#[derive(Deserialize)]
struct Model {
    limit: Option<Limit>,
}
#[derive(Deserialize)]
struct Limit {
    context: Option<u64>,
}

struct Catalog {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
    windows: HashMap<String, u64>,
}

fn read_windows(bytes: &[u8]) -> Option<HashMap<String, u64>> {
    let providers = serde_json::from_slice::<HashMap<String, Provider>>(bytes).ok()?;
    let mut windows = HashMap::new();
    for (provider, config) in providers {
        for (model, item) in config.models {
            if let Some(size) = item.limit.and_then(|l| l.context).filter(|n| *n > 0)
                && provider.len() + model.len() <= 256
                && windows.len() < 16384
            {
                windows.insert(format!("{provider}/{model}"), size);
            }
        }
    }
    Some(windows)
}

fn lookup(path: &Path, model: &str) -> Option<u64> {
    static CACHE: Mutex<Option<Catalog>> = Mutex::new(None);
    const MAX: u64 = 12 * 1024 * 1024;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let modified = meta.modified().ok()?;
    let mut guard = CACHE.lock().ok()?;
    if let Some(catalog) = guard.as_ref()
        && catalog.path == path
        && catalog.modified == modified
        && catalog.len == meta.len()
    {
        return catalog.windows.get(model).copied();
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    let windows = read_windows(&bytes)?;
    let answer = windows.get(model).copied();
    *guard = Some(Catalog {
        path: path.into(),
        modified,
        len: meta.len(),
        windows,
    });
    answer
}

pub(super) fn window(model: &str) -> Option<u64> {
    if !model.contains('/') {
        return None;
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| crate::runtime::quota_providers::default_home().join(".cache"));
    lookup(&cache.join("opencode/models.json"), model)
}

#[test]
fn exact_model_only() -> Result<(), Box<dyn std::error::Error>> {
    let windows=read_windows(br#"{"a":{"models":{"b/c":{"limit":{"context":8000}}}},"d":{"models":{"b/c":{"limit":{"context":10000}}}}}"#).ok_or("catalog")?;
    assert_eq!(windows.get("a/b/c"), Some(&8000));
    assert_eq!(windows.get("d/b/c"), Some(&10000));
    assert!(!windows.contains_key("b/c"));
    Ok(())
}
