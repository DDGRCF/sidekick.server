//! 手机默认偏好存储：读取兼容、原子落盘、失败回滚与权限。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::agent_defaults::AgentDefaultStore;

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn state_dir(tag: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-ad-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn missing_file_is_empty_store() -> TResult {
    let dir = state_dir("missing");
    let store = AgentDefaultStore::new(&dir)?;
    assert!(store.get("pi").is_none());
    assert!(store.snapshot().is_empty());
    assert_eq!(store.path(), dir.join("agent-defaults.json"));
    Ok(())
}

#[test]
fn reads_go_field_names_and_lowercase() -> TResult {
    let dir = state_dir("read");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("agent-defaults.json"),
        r#"{
  "pi": {"Tool":"pi","Model":"commandcode/deepseek-v4","ThinkingLevel":"high"},
  "codex": {"tool":"codex","model":"gpt-6.1","thinking_level":"low"}
}"#,
    )?;
    let store = AgentDefaultStore::new(&dir)?;
    let pi = store.get("pi").ok_or("应读到 pi")?;
    assert_eq!(pi.tool, "pi");
    assert_eq!(pi.model, "commandcode/deepseek-v4");
    assert_eq!(pi.thinking_level, "high");
    let codex = store.get("codex").ok_or("应读到 codex")?;
    assert_eq!(codex.model, "gpt-6.1");
    assert_eq!(codex.thinking_level, "low");
    Ok(())
}

#[test]
fn bad_json_is_reported() -> TResult {
    let dir = state_dir("bad");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    std::fs::write(dir.join("agent-defaults.json"), "not json")
        .map_err(|error| error.to_string())?;
    assert!(AgentDefaultStore::new(&dir).is_err());
    Ok(())
}

#[test]
fn set_clear_roundtrip_persists_atomically() -> TResult {
    let dir = state_dir("roundtrip");
    let mut store = AgentDefaultStore::new(&dir)?;
    let saved = store.set("claude", "  claude-opus-5-5  ", " max ")?;
    assert_eq!(saved.model, "claude-opus-5-5", "两端空白应被裁剪");
    assert_eq!(saved.thinking_level, "max");

    // 重新打开：内容仍在，且没有残留临时文件。
    let reopened = AgentDefaultStore::new(&dir)?;
    assert_eq!(
        reopened.get("claude").map(|default| default.model),
        Some("claude-opus-5-5".to_owned())
    );
    let leftovers: Vec<String> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "遗留临时文件：{leftovers:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join("agent-defaults.json"))?
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // 覆盖 + 删除。
    store.set("claude", "claude-sonnet-5-5", "")?;
    assert_eq!(
        store.get("claude").map(|default| default.model),
        Some("claude-sonnet-5-5".to_owned())
    );
    store.clear("claude")?;
    assert!(store.get("claude").is_none());
    let reopened = AgentDefaultStore::new(&dir)?;
    assert!(reopened.get("claude").is_none());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn write_failure_rolls_back_memory() -> TResult {
    let dir = state_dir("rollback");
    std::fs::create_dir_all(&dir)?;
    let mut store = AgentDefaultStore::new(&dir)?;
    store.set("pi", "model-1", "high")?;

    // 目录变成只读后落盘失败：内存状态必须回滚到上一次成功值。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))?;
        let attempted = store.set("pi", "model-2", "low");
        assert!(attempted.is_err(), "只读目录应导致落盘失败");
        assert_eq!(
            store.get("pi").map(|default| default.model),
            Some("model-1".to_owned()),
            "失败后应回滚"
        );
        // 新建条目失败也不该留下幽灵条目。
        let created = store.set("codex", "gpt-6.1", "");
        assert!(created.is_err());
        assert!(store.get("codex").is_none(), "失败的新条目应被删除");

        let cleared = store.clear("pi");
        assert!(cleared.is_err());
        assert!(store.get("pi").is_some(), "失败的删除应回滚");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
