//! Bridge/Relay TOML 配置加载、校验与工作区原子保存的对照测试（P1.3）。
//!
//! 对照 Go 基线 `internal/config/config_test.go` 与 `thinking_test.go`。
//! 全部文件位于隔离临时目录；home 与环境变量均显式注入。
#![forbid(unsafe_code)]

mod common;

use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use sidekick_core::config::{
    RelayConfig, default_bridge_config, default_bridge_config_dir_with,
    default_bridge_config_path_with, default_bridge_data_dir_with, default_bridge_socket_path_with,
    expand_home, load_bridge_with_home, load_relay_with_env, parse_go_duration_ns,
    save_bridge_workspaces_with_home,
};

const HOME: &str = "/home/tester";

#[test]
fn load_bridge_defaults_and_validate_workspace() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("cfg")?;
    let ws = tmp.path().join("ws");
    let sub = ws.join("proj");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&sub)?;
    fs::create_dir_all(&outside)?;
    symlink(&outside, ws.join("escape"))?;
    let cfg_path = tmp.write(
        "config.toml",
        &format!(
            "relay_url = \"wss://relay.example.com\"\nworkspaces = [\"{}\"]\ntools = [\"codex\", \"pi\"]\n",
            ws.display()
        ),
    )
    ?;

    let cfg = load_bridge_with_home(Some(&cfg_path), HOME)?;
    assert_eq!(cfg.relay_url, "wss://relay.example.com");
    assert_eq!(cfg.screen_idle_ms, 120);
    assert_eq!(cfg.mux_dump_lines, 2000);
    assert_eq!(cfg.max_input_bytes, 65536);
    assert!(cfg.validate_tool("codex"));
    assert!(!cfg.validate_tool("bash"));
    assert!(!cfg.validate_tool(""));

    let canonical_sub = fs::canonicalize(&sub)?;
    assert_eq!(
        cfg.validate_workspace(&sub.to_string_lossy(), HOME)?,
        canonical_sub
    );
    assert!(
        cfg.validate_workspace(&outside.to_string_lossy(), HOME)
            .is_err(),
        "外部目录应拒绝"
    );
    assert!(
        cfg.validate_workspace(&ws.join("escape").to_string_lossy(), HOME)
            .is_err(),
        "经软链逃逸到工作区外应拒绝"
    );
    assert!(cfg.validate_workspace("", HOME).is_err(), "空 cwd 应拒绝");
    assert!(
        cfg.validate_workspace("/nonexistent-sk-p13", HOME).is_err(),
        "不存在的 cwd 应拒绝"
    );

    let mut no_ws = cfg.clone();
    no_ws.workspaces.clear();
    assert!(
        no_ws
            .validate_workspace(&sub.to_string_lossy(), HOME)
            .is_err(),
        "未配置工作区应拒绝"
    );
    Ok(())
}

#[test]
fn load_bridge_missing_file_zero_limits_and_home_expansion()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("cfg-missing")?;
    let missing = tmp.path().join("nope/config.toml");
    let cfg = load_bridge_with_home(Some(&missing), HOME)?;
    assert_eq!(cfg.tools.len(), 8);
    assert_eq!(
        cfg.audit_log, "/home/tester/.local/state/sidekick-bridge/audit.jsonl",
        "默认审计路径应展开 ~"
    );
    assert!(!cfg.nvim_enabled);
    let legacy = tmp.write("old.toml", "nvim_repo = 'unused'")?;
    assert!(!load_bridge_with_home(Some(&legacy), HOME)?.nvim_enabled);
    let enabled = tmp.write("editor.toml", "nvim_enabled = true")?;
    assert!(load_bridge_with_home(Some(&enabled), HOME)?.nvim_enabled);
    assert_eq!(cfg.log_level, "info");
    assert_eq!(cfg.log_format, "text");

    let cfg_none = load_bridge_with_home(None, HOME)?;
    let mut expected_none = default_bridge_config();
    expected_none.audit_log = "/home/tester/.local/state/sidekick-bridge/audit.jsonl".to_owned();
    assert_eq!(
        cfg_none, expected_none,
        "无路径默认值应为默认配置且审计路径展开 ~"
    );

    // 显式写 0 应回落默认限额；路径字段应展开 ~。
    let path = tmp
        .write(
            "zero.toml",
            "screen_idle_ms = 0\nmux_dump_lines = -3\nstate_dir = \"~/state\"\nworkspaces = [\"~/work\"]\n",
        )
        ?;
    let cfg = load_bridge_with_home(Some(&path), HOME)?;
    assert_eq!(cfg.screen_idle_ms, 120);
    assert_eq!(cfg.mux_dump_lines, 2000);
    assert_eq!(cfg.state_dir, "/home/tester/state");
    assert_eq!(cfg.workspaces, vec!["/home/tester/work".to_owned()]);
    Ok(())
}

#[test]
fn load_bridge_thinking_fields_and_unknown_level_kept_verbatim()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("cfg-think")?;
    let path = tmp
        .write(
            "thinking.toml",
            "workspaces = [\"/tmp\"]\ntools = [\"pi\", \"claude\"]\ndefault_thinking_level = \"xhigh\"\n\
             [tool_thinking_levels]\npi = \"low\"\nclaude = \"max\"\n",
        )
        ?;
    let cfg = load_bridge_with_home(Some(&path), HOME)?;
    assert_eq!(cfg.default_thinking_level, "xhigh");
    assert_eq!(
        cfg.tool_thinking_levels.get("pi").map(String::as_str),
        Some("low")
    );
    assert_eq!(
        cfg.tool_thinking_levels.get("claude").map(String::as_str),
        Some("max")
    );

    let path2 = tmp.write("turbo.toml", "default_thinking_level = \"turbo\"\n")?;
    let cfg2 = load_bridge_with_home(Some(&path2), HOME)?;
    assert_eq!(
        cfg2.default_thinking_level, "turbo",
        "配置层应原样保存，运行时再丢弃"
    );
    Ok(())
}

#[test]
fn save_bridge_workspaces_preserves_all_fields_atomically() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = common::TempDir::new("cfg-save")?;
    let ws1 = tmp.path().join("ws1");
    let ws2 = tmp.path().join("ws2");
    let cfg_path = tmp.path().join("nested/config.toml");
    tmp.write(
        "nested/config.toml",
        &format!(
            "relay_url = \"wss://relay.example.com\"\nworkspaces = [\"{ws1}\"]\ntools = [\"codex\", \"claude\"]\n\
             log_level = \"debug\"\ndefault_thinking_level = \"low\"\ncustom_note = \"keep-me\"\n\
             [tool_runtime_modes]\ncodex = \"rpc\"\n[tool_thinking_levels]\ncodex = \"high\"\n",
            ws1 = ws1.display()
        ),
    )
    ?;

    save_bridge_workspaces_with_home(
        &cfg_path,
        &[
            ws1.to_string_lossy().into_owned(),
            "  ".into(),
            format!("{}/.", ws2.display()),
            ws1.to_string_lossy().into_owned(),
        ],
        HOME,
    )?;

    let cfg = load_bridge_with_home(Some(&cfg_path), HOME)?;
    assert_eq!(cfg.relay_url, "wss://relay.example.com", "relay_url 应保留");
    assert_eq!(cfg.log_level, "debug", "log_level 应保留");
    assert_eq!(cfg.tools.len(), 2, "tools 应保留");
    assert_eq!(
        cfg.tool_runtime_modes.get("codex").map(String::as_str),
        Some("rpc")
    );
    assert_eq!(cfg.default_thinking_level, "low", "思考等级应保留");
    assert_eq!(
        cfg.tool_thinking_levels.get("codex").map(String::as_str),
        Some("high")
    );
    assert_eq!(
        cfg.workspaces.len(),
        2,
        "应为清洗去重后的两项：{:?}",
        cfg.workspaces
    );
    assert_eq!(cfg.workspaces[0], ws1.to_string_lossy());
    assert_eq!(
        cfg.workspaces[1],
        ws2.to_string_lossy(),
        "尾随 /. 应被 Clean 清除"
    );

    let raw = fs::read_to_string(&cfg_path)?;
    assert!(
        raw.contains("keep-me"),
        "未知字段应保留（Go map 重写语义）：{raw}"
    );
    #[cfg(unix)]
    {
        let mode = fs::metadata(&cfg_path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "配置文件权限应为 0600");
    }
    assert!(
        fs::read_dir(cfg_path.parent().ok_or("配置路径应有父目录")?)?
            .filter_map(Result::ok)
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp")),
        "不应残留临时文件"
    );

    assert!(
        save_bridge_workspaces_with_home(PathBuf::new().as_path(), &["/tmp".into()], HOME).is_err(),
        "空路径应失败（Go TestSaveBridgeWorkspacesPreservesFields）"
    );
    Ok(())
}

#[test]
fn save_bridge_workspaces_corrupt_existing_file_untouched_and_create_missing()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("cfg-corrupt")?;
    let path = tmp.write("bad.toml", "not = [valid\n")?;
    let before = fs::read(&path)?;
    assert!(
        save_bridge_workspaces_with_home(&path, &["/tmp".into()], HOME).is_err(),
        "现有文件损坏时应拒绝改写"
    );
    assert_eq!(fs::read(&path)?, before, "损坏文件应原样保留");

    // 从零创建：父目录自动建立，文件仅含 workspaces。
    let fresh = tmp.path().join("deep/nested/config.toml");
    save_bridge_workspaces_with_home(&fresh, &["~/work".into()], HOME)?;
    let cfg = load_bridge_with_home(Some(&fresh), HOME)?;
    assert_eq!(
        cfg.workspaces,
        vec!["/home/tester/work".to_owned()],
        "保存时应展开 ~"
    );
    assert_eq!(cfg.tools.len(), 8, "新文件未声明 tools 时应回落默认全集");
    #[cfg(unix)]
    {
        let dir_mode = fs::metadata(fresh.parent().ok_or("新配置应有父目录")?)?
            .permissions()
            .mode();
        assert_eq!(
            dir_mode & 0o777,
            0o700,
            "新建配置目录应为 0700（基线 MkdirAll 0700）"
        );
    }
    Ok(())
}

#[test]
fn load_relay_env_overrides_and_durations() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("relay")?;
    let path = tmp.write(
        "relay.toml",
        "listen = \"127.0.0.1:9090\"\ngh_allowed_logins = [\"alice\"]\n",
    )?;
    let env: BTreeMap<&str, &str> = [
        ("RELAY_GH_CLIENT_ID", "cid"),
        ("RELAY_GH_CLIENT_SECRET", "csec"),
        ("RELAY_DB_PATH", "/data/relay.db"),
        ("RELAY_JWT_KEY_PATH", "/data/jwt.pem"),
        ("RELAY_REQUIRE_TOTP", "0"),
        ("RELAY_DEV_LOGIN", "TRUE"),
        ("RELAY_LOG_LEVEL", "warn"),
    ]
    .into_iter()
    .collect();
    let cfg = load_relay_with_env(Some(&path), &|k| env.get(k).map(ToString::to_string))?;
    assert_eq!(cfg.listen, "127.0.0.1:9090");
    assert_eq!(cfg.gh_client_id, "cid");
    assert_eq!(cfg.gh_client_secret, "csec");
    assert_eq!(cfg.db_path, "/data/relay.db");
    assert_eq!(cfg.jwt_key_path, "/data/jwt.pem");
    assert!(
        !cfg.require_totp,
        "RELAY_REQUIRE_TOTP=0 应覆盖默认 true（Go 语义：非 1/true 即 false）"
    );
    assert!(cfg.dev_login, "RELAY_DEV_LOGIN=TRUE（大小写不敏感）应启用");
    assert_eq!(cfg.log_level, "warn");
    assert_eq!(cfg.access_duration_ns()?, 15 * 60 * 1_000_000_000);
    assert_eq!(cfg.refresh_duration_ns()?, 720 * 3_600_000_000_000);

    // 空环境变量不覆盖文件值；缺失文件用默认。
    let none_env = load_relay_with_env(Some(&path), &|_| None)?;
    assert_eq!(none_env.gh_client_id, "");
    assert!(none_env.require_totp, "默认 RequireTOTP 为 true");

    // Go 时长解析。
    assert_eq!(parse_go_duration_ns("1h30m")?, 5_400_000_000_000);
    assert_eq!(parse_go_duration_ns("500ms")?, 500_000_000);
    assert_eq!(parse_go_duration_ns("1.5s")?, 1_500_000_000);
    assert_eq!(parse_go_duration_ns("-2m")?, -120_000_000_000);
    assert_eq!(parse_go_duration_ns("0")?, 0);
    assert_eq!(parse_go_duration_ns(".5s")?, 500_000_000);
    assert_eq!(parse_go_duration_ns("1.s")?, 1_000_000_000);
    assert_eq!(parse_go_duration_ns("-9223372036854775808ns")?, i64::MIN);
    for bad in ["", "10", "bogus", "1x", "h", ".s", "9223372036854775808ns"] {
        assert!(
            parse_go_duration_ns(bad).is_err(),
            "非法时长应拒绝：{bad:?}"
        );
    }
    let relay = RelayConfig {
        access_ttl: String::new(),
        ..RelayConfig::default()
    };
    assert_eq!(relay.access_duration_ns()?, 15 * 60 * 1_000_000_000);
    Ok(())
}

#[test]
fn corrupt_config_error_does_not_leak_values() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = common::TempDir::new("cfg-leak")?;
    let path = tmp.write("relay.toml", "gh_client_secret = 123456789\n")?;
    let err = match load_relay_with_env(Some(&path), &|_| None) {
        Ok(_) => return Err("类型错误应失败".into()),
        Err(e) => e,
    };
    let shown = format!("{err}");
    assert!(
        !shown.contains("123456789"),
        "错误展示不得泄露配置值：{shown}"
    );
    let bridge_path = tmp.write("bridge.toml", "mux_dump_lines = \"lots\"\n")?;
    let err2 = match load_bridge_with_home(Some(&bridge_path), HOME) {
        Ok(_) => return Err("桥接类型错误应失败".into()),
        Err(e) => e,
    };
    assert!(!format!("{err2}").contains("lots"), "桥接错误不得泄露值");
    Ok(())
}

#[test]
fn default_paths_and_expand_home() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(expand_home("~", HOME)?, "/home/tester");
    assert_eq!(expand_home("~/work/", HOME)?, "/home/tester/work");
    assert_eq!(expand_home("~other/work", HOME)?, "~other/work");
    assert_eq!(expand_home("/abs", HOME)?, "/abs");
    assert!(expand_home("~/work", "").is_err(), "需要 home 但为空应报错");

    assert_eq!(
        default_bridge_config_path_with("/xdg/config", HOME)?.to_string_lossy(),
        "/xdg/config/sidekick-bridge/config.toml"
    );
    assert_eq!(
        default_bridge_config_path_with("", HOME)?.to_string_lossy(),
        "/home/tester/.config/sidekick-bridge/config.toml"
    );
    assert!(default_bridge_config_path_with("", "").is_err());
    assert_eq!(
        default_bridge_data_dir_with("/xdg/data", HOME)?.to_string_lossy(),
        "/xdg/data/sidekick-bridge"
    );
    assert_eq!(
        default_bridge_data_dir_with("", HOME)?.to_string_lossy(),
        "/home/tester/.local/share/sidekick-bridge"
    );
    assert_eq!(
        default_bridge_config_dir_with("", HOME)?.to_string_lossy(),
        "/home/tester/.config/sidekick-bridge"
    );
    assert_eq!(
        default_bridge_socket_path_with("/run/user/1000", "/tmp", 1000).to_string_lossy(),
        "/run/user/1000/oms-v3/bridge.sock"
    );
    assert_eq!(
        default_bridge_socket_path_with("", "/tmp", 1000).to_string_lossy(),
        "/tmp/sidekick-bridge-1000.sock"
    );
    Ok(())
}
