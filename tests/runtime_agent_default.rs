//! 记住的 Agent 默认值：失效模型作废整对、级别夹取、无变化不写入。
#![forbid(unsafe_code)]

use sidekick_core::frames::{ModelOption, RuntimeMode, SessionConfig};
use sidekick_core::runtime::agent_default::{
    AgentDefault, apply_agent_default, config_request, plan_agent_default,
};

fn config() -> SessionConfig {
    SessionConfig {
        session_id: "sess-1".to_owned(),
        model: "current-model".to_owned(),
        thinking_level: "low".to_owned(),
        runtime_mode: RuntimeMode::ApprovalRequired,
        available_models: vec![
            ModelOption {
                id: "current-model".to_owned(),
                thinking_levels: vec!["off".to_owned(), "low".to_owned(), "high".to_owned()],
                ..Default::default()
            },
            ModelOption {
                id: "other-model".to_owned(),
                thinking_levels: vec!["minimal".to_owned(), "medium".to_owned()],
                ..Default::default()
            },
        ],
        available_thinking_levels: vec![
            "off".to_owned(),
            "low".to_owned(),
            "medium".to_owned(),
            "high".to_owned(),
        ],
        ..Default::default()
    }
}

#[test]
fn plans_model_and_level_for_fresh_session() {
    let plan = plan_agent_default(
        &config(),
        &AgentDefault {
            model: "other-model".to_owned(),
            thinking_level: "high".to_owned(),
        },
    );
    // other-model 只支持 minimal/medium，high 被夹到 medium。
    assert_eq!(plan, Some(("other-model".to_owned(), "medium".to_owned())));
}

#[test]
fn missing_model_invalidates_whole_pair() {
    let plan = plan_agent_default(
        &config(),
        &AgentDefault {
            model: "removed-model".to_owned(),
            thinking_level: "high".to_owned(),
        },
    );
    assert_eq!(plan, None, "模型失效时不能只应用一半");
}

#[test]
fn no_change_and_empty_defaults_are_skipped() {
    // 空模型：什么都不做。
    assert_eq!(
        plan_agent_default(&config(), &AgentDefault::default()),
        None
    );
    // 模型与级别都与当前一致：不写入。
    assert_eq!(
        plan_agent_default(
            &config(),
            &AgentDefault {
                model: "current-model".to_owned(),
                thinking_level: "low".to_owned(),
            }
        ),
        None
    );
    // 同一模型、空级别：也不写入。
    assert_eq!(
        plan_agent_default(
            &config(),
            &AgentDefault {
                model: "current-model".to_owned(),
                thinking_level: String::new(),
            }
        ),
        None
    );
    // 模型不同、空级别：切模型但不改级别。
    assert_eq!(
        plan_agent_default(
            &config(),
            &AgentDefault {
                model: "other-model".to_owned(),
                thinking_level: String::new(),
            }
        ),
        Some(("other-model".to_owned(), String::new()))
    );
}

#[test]
fn unknown_level_is_clamped_into_supported_list() {
    // 会话没有该模型的专属列表时用通用列表。
    let mut cfg = config();
    cfg.available_models.clear();
    let plan = plan_agent_default(
        &cfg,
        &AgentDefault {
            model: "current-model".to_owned(),
            thinking_level: "xhigh".to_owned(),
        },
    );
    assert_eq!(plan, Some(("current-model".to_owned(), "high".to_owned())));
}

#[test]
fn config_request_preserves_session_without_setting_permissions()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(request) = config_request(
        &config(),
        &AgentDefault {
            model: "other-model".to_owned(),
            thinking_level: "medium".to_owned(),
        },
    ) else {
        return Err("应生成请求".into());
    };
    assert_eq!(request.session_id, "sess-1");
    assert_eq!(request.model, "other-model");
    assert_eq!(request.thinking_level, "medium");
    assert_eq!(request.runtime_mode, RuntimeMode::Unspecified);
    Ok(())
}

#[test]
fn apply_reports_whether_it_wrote() {
    let mut applied = false;
    let wrote = apply_agent_default(
        &config(),
        &AgentDefault {
            model: "other-model".to_owned(),
            thinking_level: "medium".to_owned(),
        },
        |request| {
            assert_eq!(request.model, "other-model");
            applied = true;
            true
        },
    );
    assert!(wrote);
    assert!(applied);

    // 无计划时不调用 apply。
    let mut called = false;
    let wrote = apply_agent_default(&config(), &AgentDefault::default(), |_| {
        called = true;
        true
    });
    assert!(!wrote);
    assert!(!called);
}
