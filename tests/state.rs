//! 状态记录探测、解析、原子保存与同目录双实例绑定的对照测试（P1.3）。
//!
//! 对照 Go 基线 `internal/state/state_test.go` 与 `fixtures/state/state`。
//! 固定样本目录只读使用；所有写入均发生在隔离临时目录的副本上。
#![forbid(unsafe_code)]

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::net::UnixListener;

use sidekick_core::sid::generate_sid;
use sidekick_core::state::{
    Conversation, ForkInfo, Record, default_dir_with, list, list_nvim_servers_with_runtime, read,
    save,
};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/state/state")
}

fn sid(
    tool: &str,
    cwd: &str,
    instance: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    Ok(generate_sid(tool, cwd, "/home/r", "/unused", instance)?)
}

#[test]
fn list_matches_go_fixture_keys_and_fields() -> Result<(), Box<dyn std::error::Error>> {
    let recs = list(&fixture_dir())?;
    let keys: BTreeSet<&str> = recs.iter().map(|r| r.key.as_str()).collect();
    let want: BTreeSet<&str> = [
        "antigravity 59bb8 a947bb91",
        "codex 59bb842411d 00c6f0aa",
        "antigravity 59bb8",
    ]
    .into_iter()
    .collect();
    assert_eq!(
        keys, want,
        "有效记录集合应与 Go TestList 一致（损坏/旧格式/.bak/.tmp/无关 json 均跳过）"
    );
    // newest-first 不变量（同刻样本的相对次序不作断言）。
    for pair in recs.windows(2) {
        let (a, b) = (&pair[0].mod_time, &pair[1].mod_time);
        assert!(a >= b, "记录应按修改时间非增排序");
    }

    let full = recs
        .iter()
        .find(|r| r.key == "codex 59bb842411d 00c6f0aa")
        .ok_or("应找到完整 codex 记录")?;
    assert_eq!(full.tool, "codex");
    assert_eq!(full.cwd, "/home/r/Scripts/sidekick.nvim");
    assert_eq!(full.instance_id, "00c6f0aa");
    assert_eq!(full.title, "@kitty.conf :L19:C2");
    let conv = full
        .conversation
        .as_ref()
        .ok_or("完整记录应带 conversation")?;
    assert_eq!(conv.id, "01a03978-33ec-77e1-af76-0dae846c77ae");
    assert!(conv.resumable, "conversation 应可恢复");
    assert_eq!(conv.provider, "codex");
    assert_eq!(
        conv.data.get("path").and_then(|v| v.as_str()),
        Some("/redacted/sessions/rollout.jsonl")
    );

    let bare = recs
        .iter()
        .find(|r| r.key == "antigravity 59bb8")
        .ok_or("应找到无实例号记录")?;
    assert_eq!(bare.tool, "antigravity");
    assert_eq!(bare.instance_id, "");
    assert!(bare.conversation.is_none());
    Ok(())
}

#[test]
fn read_validates_key_and_rejects_old_or_corrupt() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fixture_dir();
    let rec = read(&dir, "codex 59bb842411d 00c6f0aa").ok_or("应读到完整记录")?;
    assert_eq!(rec.tool, "codex");
    assert_eq!(
        rec.conversation.as_ref().map(|c| c.id.as_str()),
        Some("01a03978-33ec-77e1-af76-0dae846c77ae")
    );
    assert!(read(&dir, "nonexistent").is_none(), "缺失键应为 None");
    // Go TestRejectOldSessionFormats：裸字符串 conversation 必须拒绝。
    assert!(
        read(&dir, "codex 59bb842411d b637004a").is_none(),
        "裸 conversation 字符串的旧格式应拒绝"
    );
    // 损坏 JSON。
    assert!(read(&dir, "codex 59bb842411d deadbeef").is_none());
    for bad in ["", " ", "../secret", "a/b", "a\\b", "..", ".", "a..b"] {
        assert!(read(&dir, bad).is_none(), "不安全键应拒绝：{bad:?}");
    }
    Ok(())
}

#[test]
fn reject_mismatched_instance_and_blank_conversation_id() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = common::TempDir::new("reject")?;
    let key = sid("codex", "/repo", None)?;
    tmp.write(
        &format!("{key}.json"),
        r#"{"tool":"codex","cwd":"/repo","instance_id":"abc12345"}"#,
    )?;
    assert!(read(tmp.path(), &key).is_none(), "实例号错配的文件应拒绝");
    assert!(
        save(
            tmp.path(),
            &Record {
                key: key.clone(),
                tool: "codex".into(),
                cwd: "/repo".into(),
                instance_id: "abc12345".into(),
                ..Record::default()
            }
        )
        .is_err(),
        "键与实例号错配时 Save 应失败"
    );

    // conversation.id 空白时整记录拒绝（parseFile 规则）。
    let key2 = sid("codex", "/repo2", None)?;
    tmp.write(
        &format!("{key2}.json"),
        r#"{"tool":"codex","cwd":"/repo2","conversation":{"id":"  ","provider":"codex","resumable":true}}"#,
    )
    ?;
    assert!(read(tmp.path(), &key2).is_none(), "空白会话 id 应拒绝");

    // 类型错误的字段（如 runtime_pid 为字符串）应拒绝而非部分接受。
    let key3 = sid("codex", "/repo3", None)?;
    tmp.write(
        &format!("{key3}.json"),
        r#"{"tool":"codex","cwd":"/repo3","runtime_pid":"seven"}"#,
    )?;
    assert!(read(tmp.path(), &key3).is_none(), "类型错误应拒绝");
    Ok(())
}

#[test]
fn list_missing_dir_is_empty_and_file_dir_errors() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("missing")?;
    let missing = tmp.path().join("nonexistent");
    let recs = list(&missing)?;
    assert!(recs.is_empty());

    let file = tmp.write("afile", "{}")?;
    assert!(list(&file).is_err(), "把文件当状态目录应报错而非静默为空");
    Ok(())
}

#[test]
fn save_atomic_permissions_backup_and_failure_preserves_original()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("save")?;
    let dir = tmp.path().join("nested/state");
    let key = sid("codex", "/tmp/demo", Some("abc12345"))?;
    let rec = Record {
        key: key.clone(),
        tool: "codex".into(),
        cwd: "/tmp/demo".into(),
        instance_id: "abc12345".into(),
        title: "codex · demo".into(),
        conversation: Some(Conversation {
            id: "thr-1".into(),
            provider: String::new(), // Go Save 应回填为 tool
            resumable: true,
            data: Default::default(),
        }),
        forked_from: Some(ForkInfo {
            provider: "codex".into(),
            id: "parent-1".into(),
            title: "父会话".into(),
        }),
        runtime_pid: i64::from(std::process::id()),
        ..Record::default()
    };
    save(&dir, &rec)?;
    let target = dir.join(format!("{key}.json"));
    let mode = fs::metadata(&target)?.permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "状态文件权限应为 0600");
    assert!(
        fs::read_dir(&dir)?
            .filter_map(Result::ok)
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp.")),
        "保存后不应残留 .tmp 文件"
    );

    let back = read(&dir, &key).ok_or("保存后应能读回")?;
    assert_eq!(back.runtime_pid, rec.runtime_pid);
    assert_eq!(back.title, "codex · demo");
    let conv = back.conversation.as_ref().ok_or("保存后应保留会话")?;
    assert_eq!(conv.provider, "codex", "空 provider 保存时应回填工具名");
    assert_eq!(
        back.forked_from.as_ref().map(|f| f.id.as_str()),
        Some("parent-1")
    );

    // 再次保存：旧内容应进入 .bak（0600），新内容生效。
    let mut rec2 = rec.clone();
    rec2.title = "second".into();
    let sentinel = dir.join("unrelated");
    fs::write(&sentinel, "unchanged")?;
    std::os::unix::fs::symlink(&sentinel, dir.join(format!("{key}.json.bak")))?;
    save(&dir, &rec2)?;
    assert_eq!(
        fs::read_to_string(&sentinel)?,
        "unchanged",
        "备份不得跟随符号链接"
    );
    let bak = fs::read_to_string(dir.join(format!("{key}.json.bak")))?;
    assert!(bak.contains("codex · demo"), ".bak 应保存上一版内容");
    let bak_mode = fs::metadata(dir.join(format!("{key}.json.bak")))?
        .permissions()
        .mode();
    assert_eq!(bak_mode & 0o777, 0o600, ".bak 权限应为 0600");
    assert_eq!(
        read(&dir, &key).ok_or("二次保存后应能读回")?.title,
        "second"
    );

    // 失败保存（键错配）不得损坏原文件。
    let before = fs::read(&target)?;
    let mut bad = rec2.clone();
    bad.key = "codex deadbeef deadbeef".into();
    assert!(save(&dir, &bad).is_err(), "键错配应失败");
    assert_eq!(
        fs::read(&target)?,
        before,
        "失败写入后原文件应保持可读且不变"
    );
    assert!(save(&dir, &Record::default()).is_err(), "空必填字段应失败");
    assert!(
        save(
            Path::new(""),
            &Record {
                tool: "codex".into(),
                cwd: "/x".into(),
                key: sid("codex", "/x", None)?,
                ..Record::default()
            }
        )
        .is_err(),
        "空目录应失败"
    );
    Ok(())
}

#[test]
fn same_cwd_two_instances_restart_bind_by_instance_not_recency()
-> Result<(), Box<dyn std::error::Error>> {
    // V1 出口：同目录两个实例重启后仍按各自键（工具+实例）绑定，
    // 未明确匹配时绝不回退到目录最新会话。
    let tmp = common::TempDir::new("dual")?;
    let dir = tmp.path().join("state");
    let cwd = "/tmp/demo-workspace";
    let key_a = sid("codex", cwd, Some("aaaaaaaa"))?;
    let key_b = sid("codex", cwd, Some("bbbbbbbb"))?;
    let mk = |key: &str, conv: &str| Record {
        key: key.into(),
        tool: "codex".into(),
        cwd: cwd.into(),
        instance_id: if key == key_a { "aaaaaaaa" } else { "bbbbbbbb" }.into(),
        conversation: Some(Conversation {
            id: conv.into(),
            provider: "codex".into(),
            resumable: true,
            data: Default::default(),
        }),
        ..Record::default()
    };
    save(&dir, &mk(&key_a, "conv-A"))?;
    save(&dir, &mk(&key_b, "conv-B"))?;

    // 模拟重启：仅从磁盘重新探测。
    let recs = list(&dir)?;
    assert_eq!(recs.len(), 2, "同目录双实例应同时存在");
    for rec in &recs {
        let want = if rec.instance_id == "aaaaaaaa" {
            "conv-A"
        } else {
            "conv-B"
        };
        assert_eq!(
            rec.conversation.as_ref().map(|c| c.id.as_str()),
            Some(want),
            "实例 {} 应绑定自己的会话",
            rec.instance_id
        );
    }
    assert_eq!(
        read(&dir, &key_a)
            .ok_or("双实例记录应可读")?
            .conversation
            .ok_or("记录应带会话")?
            .id,
        "conv-A"
    );
    assert_eq!(
        read(&dir, &key_b)
            .ok_or("双实例记录应可读")?
            .conversation
            .ok_or("记录应带会话")?
            .id,
        "conv-B"
    );
    // 未明确匹配：未知实例号不得回退到最近的同目录会话。
    let key_unknown = sid("codex", cwd, Some("cccccccc"))?;
    assert!(
        read(&dir, &key_unknown).is_none(),
        "未知实例不得按目录最新记录猜测绑定"
    );

    // B 重新绑定到新会话后，A 不受影响。
    save(&dir, &mk(&key_b, "conv-B2"))?;
    assert_eq!(
        read(&dir, &key_b)
            .ok_or("双实例记录应可读")?
            .conversation
            .ok_or("记录应带会话")?
            .id,
        "conv-B2"
    );
    assert_eq!(
        read(&dir, &key_a)
            .ok_or("双实例记录应可读")?
            .conversation
            .ok_or("记录应带会话")?
            .id,
        "conv-A"
    );

    // B 文件损坏后：B 不可用，A 仍可读；列表不猜测、不复活。
    fs::write(dir.join(format!("{key_b}.json")), b"not json{{")?;
    assert!(read(&dir, &key_b).is_none(), "损坏的 B 应不可读");
    assert_eq!(
        read(&dir, &key_a)
            .ok_or("双实例记录应可读")?
            .conversation
            .ok_or("记录应带会话")?
            .id,
        "conv-A"
    );
    let left: Vec<String> = list(&dir)?.iter().map(|r| r.key.clone()).collect();
    assert_eq!(left, vec![key_a.clone()], "损坏后列表只剩完好实例 A");
    Ok(())
}

#[test]
fn default_dir_resolution() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        default_dir_with("nvim", "/xdg/state", "/home/r")?.to_string_lossy(),
        "/xdg/state/nvim/sidekick"
    );
    assert_eq!(
        default_dir_with("", "", "/home/r")?.to_string_lossy(),
        "/home/r/.local/state/nvim/sidekick"
    );
    assert_eq!(
        default_dir_with("myapp", "/xdg/state/", "/home/r")?.to_string_lossy(),
        "/xdg/state/myapp/sidekick"
    );
    assert!(
        default_dir_with("", "", "").is_err(),
        "无 XDG 且无 home 应报错"
    );
    Ok(())
}

#[test]
fn save_omits_empty_conversation_like_go() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("omit")?;
    let key = sid("pi", "/repo", None)?;
    save(
        tmp.path(),
        &Record {
            key: key.clone(),
            tool: "pi".into(),
            cwd: "/repo".into(),
            conversation: Some(Conversation {
                id: "  ".into(),
                provider: "pi".into(),
                resumable: false,
                data: Default::default(),
            }),
            ..Record::default()
        },
    )?;
    let raw = fs::read_to_string(tmp.path().join(format!("{key}.json")))?;
    assert!(
        !raw.contains("conversation"),
        "空白 id 的会话应被省略：{raw}"
    );
    assert!(!raw.contains("instance_id"), "空实例号应省略（omitempty）");
    assert!(!raw.contains("runtime_pid"), "零 runtime_pid 应省略");
    let back = read(tmp.path(), &key).ok_or("省略会话后应能读回")?;
    assert!(back.conversation.is_none());
    Ok(())
}

#[test]
fn list_nvim_servers_filters_dead_and_discovers_runtime_sockets()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("nvim")?;
    let dir = tmp.path().join("state");
    fs::create_dir_all(&dir)?;
    let pid = std::process::id();
    let live_sock = tmp.path().join("nvim.live.0");
    fs::write(&live_sock, b"")?;
    let servers_json = format!(
        "{{{live:?}: {{\"server\": {live:?}, \"cwd\": \"/tmp/demo\", \"pid\": {pid}, \"updated_at\": 200}}, \
         \"/tmp/sk-p13-missing-nvim.sock\": {{\"server\": \"/tmp/sk-p13-missing-nvim.sock\", \"cwd\": \"/tmp/demo\", \"pid\": 99999999, \"updated_at\": 100}}}}",
        live = live_sock.to_string_lossy().into_owned(),
    );
    fs::write(dir.join("nvim-servers.json"), servers_json)?;

    let rt_dir = tmp.path().join("runtime");
    fs::create_dir_all(&rt_dir)?;
    let live_rt = rt_dir.join(format!("nvim.{pid}.0"));
    let _live_listener = UnixListener::bind(&live_rt)?;
    let stale_rt = rt_dir.join("nvim.99999999.0");
    let _stale_listener = UnixListener::bind(&stale_rt)?;

    let srvs = list_nvim_servers_with_runtime(&dir, &rt_dir);
    assert!(
        srvs.iter()
            .all(|s| s.server != "/tmp/sk-p13-missing-nvim.sock"),
        "缺失且死 PID 的注册项应过滤：{srvs:?}"
    );
    assert!(
        srvs.iter().all(|s| s.server != stale_rt.to_string_lossy()),
        "陈旧 runtime socket 应过滤"
    );
    let registered = srvs
        .iter()
        .find(|s| s.server == live_sock.to_string_lossy())
        .ok_or("活注册项应在结果中")?;
    assert_eq!(registered.pid, i64::from(pid));
    assert_eq!(registered.cwd, "/tmp/demo");
    let discovered = srvs
        .iter()
        .find(|s| s.server == live_rt.to_string_lossy())
        .ok_or("runtime 活 socket 应被发现")?;
    assert_eq!(discovered.pid, i64::from(pid));
    assert!(
        !discovered.cwd.is_empty(),
        "应从 /proc/<pid>/cwd 补全工作目录"
    );
    for pair in srvs.windows(2) {
        assert!(
            pair[0].updated_at >= pair[1].updated_at,
            "应按更新时间非增排序"
        );
    }
    Ok(())
}

#[test]
fn list_nvim_servers_accepts_slice_form_and_missing_file() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = common::TempDir::new("nvim-slice")?;
    let rt_empty = tmp.path().join("rt");
    fs::create_dir_all(&rt_empty)?;
    assert!(
        list_nvim_servers_with_runtime(tmp.path(), &rt_empty).is_empty(),
        "无注册表且无 runtime socket 应为空"
    );
    let live_sock = tmp.path().join("nvim.slice.0");
    fs::write(&live_sock, b"")?;
    fs::write(
        tmp.path().join("nvim-servers.json"),
        format!(
            "[{{\"server\": {:?}, \"cwd\": \"\", \"pid\": {}, \"updated_at\": 50}}]",
            live_sock.to_string_lossy(),
            std::process::id()
        ),
    )?;
    let srvs = list_nvim_servers_with_runtime(tmp.path(), &rt_empty);
    assert_eq!(srvs.len(), 1, "数组形注册表应被接受：{srvs:?}");
    assert!(!srvs[0].cwd.is_empty(), "空 cwd 且 pid>0 时应从 /proc 补全");
    Ok(())
}

#[test]
fn failed_replace_cleans_only_its_temporary_file() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("failed-replace")?;
    let dir = tmp.path();
    let rec = Record {
        key: "codex 59bb842411d".into(),
        tool: "codex".into(),
        cwd: "/home/r/Scripts/sidekick.nvim".into(),
        ..Record::default()
    };
    let target = dir.join(format!("{}.json", rec.key));
    fs::create_dir(&target)?;
    fs::write(target.join("keep"), b"old")?;
    assert!(matches!(
        save(dir, &rec),
        Err(sidekick_core::state::StateError::Io(_))
    ));
    assert_eq!(fs::read(target.join("keep"))?, b"old");
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    Ok(())
}
