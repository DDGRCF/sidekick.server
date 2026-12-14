//! 命令目录：三种 Provider 的声明形状、校验规则与整体替换语义。
#![forbid(unsafe_code)]

use serde_json::json;
use sidekick_core::frames::SlashCommandSource;
use sidekick_core::runtime::commands::{CommandCatalog, CommandSpec, to_slash_commands};

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 基线 `TestCommandsFromAgentAnnouncements` 的等价断言（三种声明形状）。
#[test]
fn catalog_accepts_all_announcement_shapes() -> TResult {
    let cases = [
        // Claude：name + argumentHint
        json!([{"name": "review", "argumentHint": "target"}]),
        // Pi：name + input.hint
        json!([{"name": "review", "input": {"hint": "target"}}]),
        // ACP：带前导斜杠 + input.hint
        json!([{"name": "/review", "input": {"hint": "target"}}]),
    ];
    for case in cases {
        let catalog = CommandCatalog::new();
        catalog.replace_from_json(&case);
        let snapshot = catalog.snapshot();
        assert_eq!(snapshot.len(), 1, "case={case}");
        assert_eq!(snapshot[0].name, "review", "前导斜杠要去掉");
        assert_eq!(snapshot[0].args_hint, "target");
        assert_eq!(snapshot[0].source, SlashCommandSource::Plugin);

        // 新声明为空必须清空旧目录（基线的 stale catalog 断言）。
        catalog.replace_from_json(&json!([]));
        assert!(catalog.snapshot().is_empty(), "空声明要清空目录");
    }
    Ok(())
}

#[test]
fn invalid_names_are_dropped_and_hint_precedence_holds() -> TResult {
    let specs = vec![
        CommandSpec {
            name: "  /ok  ".to_owned(),
            argument_hint: "arg".to_owned(),
            input_hint: "input".to_owned(),
            ..Default::default()
        },
        CommandSpec {
            name: "   ".to_owned(),
            ..Default::default()
        },
        CommandSpec {
            name: "has space".to_owned(),
            ..Default::default()
        },
        CommandSpec {
            name: "/".to_owned(),
            ..Default::default()
        },
    ];
    let commands = to_slash_commands(&specs);
    assert_eq!(commands.len(), 1, "只保留合法名字: {commands:?}");
    assert_eq!(commands[0].name, "ok");
    assert_eq!(commands[0].args_hint, "input", "input.hint 优先");
    Ok(())
}

#[test]
fn catalog_replace_is_idempotent_and_snapshot_is_a_copy() -> TResult {
    let catalog = CommandCatalog::new();
    assert!(catalog.is_empty());
    let specs = CommandSpec::parse_list(&json!([
        {"name": "one", "description": "first"},
        {"name": "two", "description": "second"}
    ]));
    catalog.replace(&specs);
    assert_eq!(catalog.len(), 2);

    // 快照是副本：改它不影响目录。
    let mut snapshot = catalog.snapshot();
    snapshot.clear();
    assert_eq!(catalog.len(), 2);

    // 只声明一条时旧目录被整体替换。
    catalog.replace(&CommandSpec::parse_list(&json!([{"name": "three"}])));
    let snapshot = catalog.snapshot();
    let names: Vec<&str> = snapshot
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    assert_eq!(names, vec!["three"]);
    Ok(())
}
