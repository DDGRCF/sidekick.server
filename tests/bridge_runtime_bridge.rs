//! RPC 会话配置桥：control 路径、sideband 快照、命令写入覆盖与审批校验。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::runtime_bridge::{
    DEFAULT_THINKING_LEVELS, config_command_line, config_from_pi_snapshot,
    control_path_for_session, find_pending_request, overlay_config_request, parse_pi_snapshot,
    sibling_control_file, validate_approval_decision, validate_respond_request,
};
use sidekick_core::frames::{
    ErrorCode, RuntimeRequest, RuntimeRequestKind, RuntimeRequestOption, SetSessionConfigRequest,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

static COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sk-rtb-{tag}-{unique}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn sibling_control_paths() {
    let base = PathBuf::from("/tmp/session.json");
    assert_eq!(
        sibling_control_file(&base, ".state.json"),
        PathBuf::from("/tmp/session.state.json")
    );
    assert_eq!(
        sibling_control_file(&base, ".cmd.jsonl"),
        PathBuf::from("/tmp/session.cmd.jsonl")
    );
    // 非 .json 结尾直接追加。
    assert_eq!(
        sibling_control_file(&PathBuf::from("/tmp/session"), ".state.json"),
        PathBuf::from("/tmp/session.state.json")
    );
}

#[test]
fn reads_control_path_from_state_record() -> TResult {
    let dir = temp_dir("state")?;
    // 记录键必须与工具+目录推导出的 SID 一致。
    let sid =
        sidekick_core::sid::generate_sid("claude", "/repo", "/home/user", "/", Some("12345678"))?;
    let mut record = sidekick_core::state::Record {
        key: sid.clone(),
        tool: "claude".to_owned(),
        cwd: "/repo".to_owned(),
        instance_id: "12345678".to_owned(),
        ..Default::default()
    };
    let mut data = serde_json::Map::new();
    data.insert(
        "control".to_owned(),
        serde_json::Value::String("/tmp/session.json".to_owned()),
    );
    record.conversation = Some(sidekick_core::state::Conversation {
        id: "conv-1".to_owned(),
        provider: "claude".to_owned(),
        resumable: true,
        data,
    });
    sidekick_core::state::save(&dir, &record)?;

    assert_eq!(
        control_path_for_session(&dir, &sid),
        Some(PathBuf::from("/tmp/session.json"))
    );
    assert!(control_path_for_session(&dir, "missing").is_none());
    assert!(control_path_for_session(&PathBuf::from(""), &sid).is_none());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn parses_pi_snapshot_into_config() -> TResult {
    let raw = br#"{
        "model":"commandcode/deepseek-v4",
        "thinkingLevel":"high",
        "availableThinkingLevels":["off","low","high"],
        "availableModels":[
            {"id":"commandcode/deepseek-v4","provider":"commandcode","name":"DeepSeek","reasoning":true,"thinkingLevels":["off","low","high"]},
            {"id":"other/model","provider":"other","name":"Other","reasoning":false}
        ]
    }"#;
    let snapshot = parse_pi_snapshot(raw)?;
    assert_eq!(snapshot.model, "commandcode/deepseek-v4");
    let config = config_from_pi_snapshot("sid-1", &snapshot);
    assert_eq!(config.session_id, "sid-1");
    assert!(config.supports_interrupt);
    assert_eq!(config.model, "commandcode/deepseek-v4");
    assert_eq!(config.thinking_level, "high");
    assert_eq!(config.available_models.len(), 2);
    assert!(config.available_models[0].current);
    // 该模型未声明级别：回落到快照里的全局列表（而非内置兜底）。
    let _ = DEFAULT_THINKING_LEVELS;
    assert_eq!(
        config.available_models[1].thinking_levels,
        vec!["off".to_owned(), "low".to_owned(), "high".to_owned()]
    );

    // 空快照：思考级别回落到 5 档兜底。
    let empty = parse_pi_snapshot(b"{}")?;
    let config = config_from_pi_snapshot("sid-2", &empty);
    assert_eq!(
        config.available_thinking_levels.len(),
        DEFAULT_THINKING_LEVELS.len()
    );
    assert!(config.available_models.is_empty());
    assert!(parse_pi_snapshot(b"not json").is_err());
    Ok(())
}

#[test]
fn builds_sideband_commands() -> TResult {
    let set_model = SetSessionConfigRequest {
        session_id: "sid".to_owned(),
        model: "m1".to_owned(),
        thinking_level: "high".to_owned(),
        ..Default::default()
    };
    let line = config_command_line(&set_model).ok_or("应生成命令")?;
    let parsed: serde_json::Value = serde_json::from_str(&line)?;
    assert_eq!(parsed["type"], "set_model");
    assert_eq!(parsed["model"], "m1");
    assert_eq!(parsed["thinkingLevel"], "high");

    let set_level = SetSessionConfigRequest {
        session_id: "sid".to_owned(),
        thinking_level: "low".to_owned(),
        ..Default::default()
    };
    let line = config_command_line(&set_level).ok_or("应生成命令")?;
    let parsed: serde_json::Value = serde_json::from_str(&line)?;
    assert_eq!(parsed["type"], "set_thinking_level");
    assert_eq!(parsed["level"], "low");

    // 两个都空：不写命令。
    assert!(
        config_command_line(&SetSessionConfigRequest {
            session_id: "sid".to_owned(),
            ..Default::default()
        })
        .is_none()
    );
    Ok(())
}

#[test]
fn overlays_request_onto_snapshot() -> TResult {
    let raw = br#"{
        "model":"old","thinkingLevel":"low",
        "availableModels":[
            {"id":"old","thinkingLevels":["low"]},
            {"id":"new","thinkingLevels":["high","max"]}
        ]
    }"#;
    let snapshot = parse_pi_snapshot(raw)?;
    let mut config = config_from_pi_snapshot("sid", &snapshot);
    overlay_config_request(
        &mut config,
        &SetSessionConfigRequest {
            session_id: "sid".to_owned(),
            model: "new".to_owned(),
            thinking_level: "max".to_owned(),
            ..Default::default()
        },
    );
    assert_eq!(config.model, "new");
    assert_eq!(config.thinking_level, "max");
    assert!(config.available_models[1].current);
    assert!(!config.available_models[0].current);
    // 当前模型的级别列表被提升为全局列表。
    assert_eq!(
        config.available_thinking_levels,
        vec!["high".to_owned(), "max".to_owned()]
    );
    Ok(())
}

#[test]
fn validates_approval_decisions() -> TResult {
    let pending = RuntimeRequest {
        request_id: "req-1".to_owned(),
        kind: RuntimeRequestKind::Approval,
        approval_options: vec![
            RuntimeRequestOption {
                id: "accept".to_owned(),
                label: "允许".to_owned(),
                ..Default::default()
            },
            RuntimeRequestOption {
                id: "decline".to_owned(),
                label: "拒绝".to_owned(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert!(validate_approval_decision(&pending, "accept", false).is_ok());
    // 未提供的决策被拒绝。
    let error = validate_approval_decision(&pending, "approve-always", false)
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.0, ErrorCode::InvalidArgument);
    assert_eq!(error.1, "approval decision was not offered");
    // 取消或非审批请求不受限。
    assert!(validate_approval_decision(&pending, "", true).is_ok());
    let user_input = RuntimeRequest {
        kind: RuntimeRequestKind::UserInput,
        ..Default::default()
    };
    assert!(validate_approval_decision(&user_input, "whatever", false).is_ok());
    Ok(())
}

#[test]
fn finds_pending_and_validates_respond_fields() -> TResult {
    let pending = vec![
        RuntimeRequest {
            request_id: "a".to_owned(),
            ..Default::default()
        },
        RuntimeRequest {
            request_id: "b".to_owned(),
            title: "详情".to_owned(),
            ..Default::default()
        },
    ];
    assert_eq!(
        find_pending_request(&pending, "b").map(|request| request.title),
        Some("详情".to_owned())
    );
    assert!(find_pending_request(&pending, "c").is_none());

    assert!(validate_respond_request("sid", "req").is_ok());
    let error = validate_respond_request("  ", "req")
        .err()
        .ok_or("应拒绝")?;
    assert_eq!(error.0, ErrorCode::InvalidArgument);
    assert!(validate_respond_request("sid", " ").is_err());
    Ok(())
}
