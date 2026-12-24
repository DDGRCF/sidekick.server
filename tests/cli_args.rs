//! 二进制参数解析：子命令路由与标志默认值。
#![forbid(unsafe_code)]

use sidekick_core::cli::{
    BridgeCommand, DEFAULT_RELAY_CONFIG, default_enroll_png, parse_bridge_command, parse_ctl_flags,
    parse_enroll_flags, parse_flags, parse_login_flags, parse_relay_args, parse_serve_flags,
    parse_socket_flags, resolve_cfg_path,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|item| (*item).to_owned()).collect()
}

#[test]
fn bridge_command_routing() {
    assert_eq!(parse_bridge_command(&[]), BridgeCommand::Invalid);
    for version in ["-version", "--version", "version"] {
        assert_eq!(
            parse_bridge_command(&args(&[version])),
            BridgeCommand::Version
        );
    }
    assert_eq!(
        parse_bridge_command(&args(&["serve"])),
        BridgeCommand::Serve
    );
    assert_eq!(parse_bridge_command(&args(&["stop"])), BridgeCommand::Stop);
    assert_eq!(
        parse_bridge_command(&args(&["status"])),
        BridgeCommand::Status
    );
    assert_eq!(parse_bridge_command(&args(&["ctl"])), BridgeCommand::Ctl);
    assert_eq!(
        parse_bridge_command(&args(&["login"])),
        BridgeCommand::Login
    );
    assert_eq!(
        parse_bridge_command(&args(&["logout"])),
        BridgeCommand::Logout
    );
    assert_eq!(
        parse_bridge_command(&args(&["whoami"])),
        BridgeCommand::Whoami
    );
    assert_eq!(
        parse_bridge_command(&args(&["enroll"])),
        BridgeCommand::Enroll
    );
    assert_eq!(
        parse_bridge_command(&args(&["bogus"])),
        BridgeCommand::Invalid
    );
}

#[test]
fn generic_flag_parsing() -> TResult {
    let flags = parse_flags(
        &args(&[
            "-a",
            "1",
            "-b=2",
            "--c",
            "three",
            "-d",
            "-e=false",
            "stop-here",
            "-f",
            "x",
        ]),
        &["d", "e"],
        &["a", "b", "c", "f"],
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(flags.get("a").map(String::as_str), Some("1"));
    assert_eq!(flags.get("b").map(String::as_str), Some("2"));
    assert_eq!(flags.get("c").map(String::as_str), Some("three"));
    assert_eq!(flags.get("d").map(String::as_str), Some("true"));
    assert_eq!(flags.get("e").map(String::as_str), Some("false"));
    // 第一个非标志参数之后全部忽略。
    assert!(!flags.contains_key("f"));

    // 布尔值的各种写法。
    for truthy in ["true", "1", "t", "TRUE", "True"] {
        let parsed = parse_flags(&args(&[&format!("-v={truthy}")]), &["v"], &[])
            .map_err(|e| e.to_string())?;
        assert_eq!(parsed.get("v").map(String::as_str), Some("true"));
    }
    for falsy in ["false", "0", "f", "FALSE"] {
        let parsed = parse_flags(&args(&[&format!("-v={falsy}")]), &["v"], &[])
            .map_err(|e| e.to_string())?;
        assert_eq!(parsed.get("v").map(String::as_str), Some("false"));
    }
    // 错误分支：未知标志、缺值、非法布尔。
    assert!(parse_flags(&args(&["-x"]), &[], &["a"]).is_err());
    assert!(parse_flags(&args(&["-a"]), &[], &["a"]).is_err());
    assert!(parse_flags(&args(&["-v=maybe"]), &["v"], &[]).is_err());
    // 双横线终止。
    let flags = parse_flags(&args(&["--", "-a", "1"]), &[], &["a"]).map_err(|e| e.to_string())?;
    assert!(flags.is_empty());
    // 单独 "-" 不是标志。
    let flags = parse_flags(&args(&["-"]), &[], &["a"]).map_err(|e| e.to_string())?;
    assert!(flags.is_empty());
    Ok(())
}

#[test]
fn serve_and_socket_flags() -> TResult {
    let parsed = parse_serve_flags(&args(&["-config", "/etc/bridge.toml", "-socket", "/tmp/s"]))
        .map_err(|e| e.to_string())?;
    assert_eq!(parsed.config, "/etc/bridge.toml");
    assert_eq!(parsed.socket, "/tmp/s");
    // 默认值：空串交由调用方补默认。
    let parsed = parse_serve_flags(&[]).map_err(|e| e.to_string())?;
    assert!(parsed.config.is_empty());
    assert_eq!(
        parse_socket_flags(&args(&["-socket=/run/x.sock"])).map_err(|e| e.to_string())?,
        "/run/x.sock"
    );
    assert!(
        parse_socket_flags(&[])
            .map_err(|e| e.to_string())?
            .is_empty()
    );
    assert_eq!(
        resolve_cfg_path("", "/home/u/.config/x.toml"),
        "/home/u/.config/x.toml"
    );
    assert_eq!(resolve_cfg_path("/a/b", "/home/u/.config/x.toml"), "/a/b");
    Ok(())
}

#[test]
fn ctl_flags_defaults_and_overrides() -> TResult {
    // 缺子命令给出用法。
    let missing = parse_ctl_flags(&[]);
    assert!(missing.is_err());
    // 默认：lines 2000、limit 100、after 0、submit 为假。
    let parsed = parse_ctl_flags(&args(&["capture"])).map_err(|e| e.to_string())?;
    assert_eq!(parsed.cmd, "capture");
    assert_eq!(parsed.lines, 2000);
    assert_eq!(parsed.limit, 100);
    assert_eq!(parsed.after, 0);
    assert!(!parsed.submit);
    assert!(parsed.keys.is_empty());
    // 覆盖。
    let parsed = parse_ctl_flags(&args(&[
        "start",
        "-tool",
        "codex",
        "-cwd",
        "/w",
        "-resume",
        "c1",
        "-instance",
        "inst",
        "-submit",
        "-key",
        "enter,ctrl_c",
        "-lines",
        "50",
        "-after",
        "12",
        "-limit",
        "7",
    ]))
    .map_err(|e| e.to_string())?;
    assert_eq!(parsed.cmd, "start");
    assert_eq!(parsed.tool, "codex");
    assert_eq!(parsed.cwd, "/w");
    assert_eq!(parsed.resume, "c1");
    assert_eq!(parsed.instance, "inst");
    assert!(parsed.submit);
    assert_eq!(parsed.keys, vec!["enter".to_owned(), "ctrl_c".to_owned()]);
    assert_eq!(parsed.lines, 50);
    assert_eq!(parsed.after, 12);
    assert_eq!(parsed.limit, 7);
    // 非法数字。
    assert!(parse_ctl_flags(&args(&["capture", "-lines", "abc"])).is_err());
    assert!(parse_ctl_flags(&args(&["capture", "-limit", "-1"])).is_err());
    Ok(())
}

#[test]
fn login_enroll_and_relay_flags() -> TResult {
    let login = parse_login_flags(&args(&[
        "-config",
        "/c.toml",
        "-relay",
        "https://r",
        "-name",
        "laptop",
        "-dev",
    ]))
    .map_err(|e| e.to_string())?;
    assert_eq!(login.config, "/c.toml");
    assert_eq!(login.relay, "https://r");
    assert_eq!(login.name, "laptop");
    assert!(login.dev);
    let login = parse_login_flags(&[]).map_err(|e| e.to_string())?;
    assert!(!login.dev && login.relay.is_empty());

    let default_png = default_enroll_png("/home/me");
    assert_eq!(
        default_png,
        "/home/me/.local/state/sidekick-bridge/enroll-qr.png"
    );
    let enroll = parse_enroll_flags(&[], &default_png).map_err(|e| e.to_string())?;
    assert_eq!(enroll.png, default_png);
    assert!(enroll.socket.is_empty());
    let enroll = parse_enroll_flags(
        &args(&["-png", "/tmp/q.png", "-socket", "/tmp/s"]),
        &default_png,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(enroll.png, "/tmp/q.png");
    assert_eq!(enroll.socket, "/tmp/s");

    let relay = parse_relay_args(&[]).map_err(|e| e.to_string())?;
    assert!(!relay.version);
    assert_eq!(relay.config, DEFAULT_RELAY_CONFIG);
    let relay = parse_relay_args(&args(&["-version", "-config", "/etc/r.toml"]))
        .map_err(|e| e.to_string())?;
    assert!(relay.version);
    assert_eq!(relay.config, "/etc/r.toml");
    assert!(parse_relay_args(&args(&["-nope"])).is_err());
    Ok(())
}

#[test]
fn ctl_capabilities_are_available_offline() -> TResult {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_sidekick-bridge"))
        .args(["ctl", "capabilities"])
        .env_clear()
        .output()?;
    assert!(output.status.success(), "无法离线查询本地 CLI");
    let data: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(data["version"], 1);
    assert_eq!(data["commands"]["watch"]["stream"], true);
    assert_eq!(data["commands"]["send"]["write"], true);
    assert_eq!(data["commands"]["ui"]["write"], true);
    assert_eq!(
        data["commands"]["stop"]["required"],
        serde_json::json!(["id"])
    );
    Ok(())
}

#[test]
fn control_rejects_ambiguous_or_unscoped_writes_before_connect() -> TResult {
    for (params, stdin) in [
        (vec!["call"], r#"{"cmd":"stop"}"#),
        (vec!["call"], r#"{"cmd":"stop","id":" "}"#),
        (vec!["call"], r#"{"cmd":"stop","id":"s","socket":"/bad"}"#),
        (
            vec!["call"],
            r#"{"cmd":"send","id":"s","conv":"c","text":12}"#,
        ),
        (
            vec!["call"],
            r#"{"cmd":"rpc_send","id":"s","conv":"c","text":"secret"}"#,
        ),
        (vec!["call"], r#"{"cmd":"keys","id":"s","keys":["bad"]}"#),
        (
            vec!["call"],
            r#"{"cmd":"messages","tool":"pi","conv":"c","limit":501}"#,
        ),
        (vec!["call"], r#"{"cmd":"status"} {"cmd":"status"}"#),
        (
            vec![
                "send", "--id", "s", "--conv", "c", "--text", "secret", "--stdin",
            ],
            "secret",
        ),
        (
            vec!["respond", "--id", "s", "--conv", "c", "--stdin"],
            "bad",
        ),
        (vec!["stop", "--id", "s", "--id", "other"], ""),
        (vec!["interrupt", "--id", "s"], ""),
        (
            vec!["watch", "--id", "s", "--conv", "c", "--after", "7"],
            "",
        ),
        (vec!["session", "--id", "s", "unexpected"], ""),
    ] {
        let mut out = Vec::new();
        let mut argv = args(&params);
        argv.extend(args(&["--socket", "/nonexistent/docklet-test.sock"]));
        assert!(!sidekick_core::cli::run_control(
            &argv,
            &mut stdin.as_bytes(),
            &mut out
        ));
        let reply: serde_json::Value = serde_json::from_slice(&out)?;
        assert_eq!(reply["code"], "ERROR_CODE_INVALID_ARGUMENT");
        assert!(!reply.to_string().contains("secret"));
    }
    Ok(())
}

#[test]
fn control_bounds_stdin_and_reports_unavailable_socket() -> TResult {
    for (input, code) in [
        (
            vec![b' '; 4 * 1024 * 1024 + 1],
            "ERROR_CODE_INVALID_ARGUMENT",
        ),
        (br#"{"cmd":"status"}"#.to_vec(), "ERROR_CODE_UNAVAILABLE"),
    ] {
        let mut out = Vec::new();
        assert!(!sidekick_core::cli::run_control(
            &args(&["call", "--socket", "/nonexistent/docklet-test.sock"]),
            &mut input.as_slice(),
            &mut out
        ));
        let reply: serde_json::Value = serde_json::from_slice(&out)?;
        assert_eq!(reply["code"], code);
    }
    Ok(())
}
