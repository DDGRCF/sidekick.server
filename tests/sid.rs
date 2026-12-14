//! SID 路径规整、解析与生成的对照测试（P1.1 + P1.2）。
//!
//! 对照 Go 基线 `internal/sid/sid.go` 与 `sid_test.go`。固定向量直接读取
//! `fixtures/sid/vectors.json` 并用 `serde_json::Value` 逐项核对，未知
//! kind 使测试失败；虚拟 home `/home/r` 与相对路径基准来自样本的
//! `nvim_cwd`，显式注入，不依赖执行机器的真实目录，也不创建样本路径。
#![forbid(unsafe_code)]

use std::error::Error;

use serde_json::Value;
use sidekick_core::sid::{
    GenerateSidError, NormalizeCwdError, generate_sid, normalize_cwd, parse_sid,
};

const HOME: &str = "/home/r";
const BASE: &str = "/home/r/Scripts/sidekick.nvim/app/server";
fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str, Box<dyn Error>> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("向量缺少字符串字段 {key}").into())
}

#[test]
fn matches_neovim_vectors() -> Result<(), Box<dyn Error>> {
    let doc: Value = serde_json::from_str(include_str!("../fixtures/sid/vectors.json"))?;
    let base = required_str(&doc, "nvim_cwd")?;
    let cases = doc["cases"].as_array().ok_or("缺少样本数组")?;
    let (mut paths, mut ids) = (0, 0);
    for case in cases {
        let cwd = required_str(case, "cwd")?;
        let expected = required_str(case, "out")?;
        match required_str(case, "kind")? {
            "cwd" => {
                paths += 1;
                assert_eq!(normalize_cwd(cwd, HOME, base)?, expected, "cwd = {cwd:?}");
            }
            "sid" => {
                ids += 1;
                let tool = required_str(case, "tool")?;
                let instance = case
                    .get("instance_id")
                    .map(|v| v.as_str().ok_or("实例号必须是字符串"))
                    .transpose()?
                    .filter(|id| !id.is_empty());
                let generated = generate_sid(tool, cwd, HOME, base, instance)?;
                assert_eq!(generated, expected, "tool = {tool:?}, cwd = {cwd:?}");
                let parsed = parse_sid(&generated).ok_or("生成的 SID 无法解析")?;
                assert_eq!((parsed.tool, parsed.instance_id), (tool, instance));
                assert_eq!(Some(parsed.hash), expected.split(' ').nth(1));
            }
            other => return Err(format!("未知向量 kind {other:?}").into()),
        }
    }
    assert_eq!((paths, ids), (8, 9), "需要验证全部 17 项样本");
    Ok(())
}

#[test]
fn normalize_cwd_is_lexical() -> Result<(), NormalizeCwdError> {
    for (cwd, expected) in [
        ("~", HOME),
        ("~/", HOME),
        ("~//demo", "/home/r/demo"),
        ("~foo/demo", "/work/~foo/demo"),
        ("/", "/"),
        ("///", "/"),
        ("//tmp///x/", "/tmp/x"),
        ("/../tmp/./x", "/tmp/x"),
        (".", "/work"),
        ("./app/", "/work/app"),
        ("../../..", "/"),
        ("/link-to-project/../x", "/x"),
        ("dïr with spaces/", "/work/dïr with spaces"),
    ] {
        assert_eq!(
            normalize_cwd(cwd, HOME, "/work")?,
            expected,
            "cwd = {cwd:?}"
        );
    }
    assert_eq!(normalize_cwd("~/demo", "/home/r/", "")?, "/home/r/demo");
    assert_eq!(normalize_cwd("/tmp/./x", "", "")?, "/tmp/x");
    Ok(())
}

#[test]
fn normalize_cwd_rejects_missing_inputs() {
    use NormalizeCwdError::*;
    for (cwd, home, base, expected) in [
        ("", HOME, BASE, EmptyCwd),
        ("~", "", BASE, EmptyHome),
        ("app/server", HOME, "", EmptyCurrentDir),
        ("app/server", HOME, "relative", RelativeCurrentDir),
    ] {
        assert_eq!(
            normalize_cwd(cwd, home, base),
            Err(expected),
            "cwd = {cwd:?}"
        );
    }
}

#[test]
fn parse_sid_accepts_without_and_with_instance() {
    let parsed = parse_sid("codex 59bb842411d");
    assert_eq!(
        parsed.map(|p| (p.tool, p.hash, p.instance_id)),
        Some(("codex", "59bb842411d", None)),
        "两段 SID 应解析且实例为空"
    );
    let parsed = parse_sid("codex 59bb842411d a947bb91");
    assert_eq!(
        parsed.map(|p| (p.tool, p.hash, p.instance_id)),
        Some(("codex", "59bb842411d", Some("a947bb91"))),
        "三段 SID 应解析实例号"
    );
    let parsed = parse_sid("antigravity 59bb8");
    assert_eq!(
        parsed.map(|p| (p.tool, p.hash, p.instance_id)),
        Some(("antigravity", "59bb8", None)),
        "工具名长度决定哈希长度"
    );
}

#[test]
fn parse_sid_hash_length_follows_tool_byte_length() {
    for (bytes, digits) in [
        (15, 1),
        (16, 0),
        (17, 64),
        (18, 63),
        (80, 1),
        (81, 0),
        (82, 0),
    ] {
        let tool = "a".repeat(bytes);
        let hash = "f".repeat(digits);
        let name = format!("{tool} {hash}");
        assert_eq!(
            parse_sid(&name).map(|p| p.hash),
            Some(hash.as_str()),
            "工具名 {bytes} 字节"
        );
        assert_eq!(parse_sid(&format!("{name}0")), None, "哈希过长 {bytes}");
    }
    assert_eq!(
        parse_sid("éé 0123456789ab").map(|p| p.hash),
        Some("0123456789ab")
    );
    assert_eq!(parse_sid("éé 0123456789abcd"), None);
    // 空哈希仍占一段，不能合并连续空格。
    assert_eq!(
        parse_sid("abcdefghijklmnop  deadbeef").and_then(|p| p.instance_id),
        Some("deadbeef")
    );
}

#[test]
fn parse_sid_rejects_go_invalid_cases() {
    let invalid = [
        "",
        "codex",
        "codex 59bb842411d a947bb91 extra",
        "codex wronglen a947bb91",
        "codex 59bb842411Z a947bb91",
        "codex 59bb842411d bad_iid",
        "codex 59bb842411d ABCDEF12",
        " 59bb842411d",
    ];
    for name in invalid {
        assert_eq!(parse_sid(name), None, "应拒绝基线无效 SID {name:?}");
    }
}

#[test]
fn parse_sid_rejects_wrong_lengths_and_instance_shapes() {
    let invalid = [
        "codex 59bb842411",
        "codex 59bb842411dd",
        "codex 59BB842411D",
        "codex  59bb842411d",
        "codex 59bb842411d ",
        "codex 59bb842411d a947bb9",
        "codex 59bb842411d a947bb911",
        "codex 59bb842411d A947BB91",
    ];
    for name in invalid {
        assert_eq!(
            parse_sid(name),
            None,
            "应拒绝长度或大小写错误的 SID {name:?}"
        );
    }
}

#[test]
fn generate_sid_round_trips_through_parse_sid() -> Result<(), GenerateSidError> {
    let cases: [(String, &str, Option<&str>); 11] = [
        ("codex".to_owned(), "/home/r/Scripts/sidekick.nvim", None),
        (
            "codex".to_owned(),
            "/home/r/Scripts/sidekick.nvim",
            Some("a947bb91"),
        ),
        ("antigravity".to_owned(), "/tmp/x", Some("00000000")),
        ("éé".to_owned(), "/tmp/x", None),
        ("codex".to_owned(), "/tmp/dïr-ünïcode", Some("deadbeef")),
        ("a".repeat(15), "/tmp/x", None),
        ("a".repeat(16), "/tmp/x", Some("deadbeef")),
        ("a".repeat(17), "/tmp/x", None),
        ("a".repeat(18), "/tmp/x", None),
        ("a".repeat(81), "/tmp/x", None),
        ("a".repeat(82), "/tmp/x", Some("0123abcd")),
    ];
    for (tool, cwd, instance) in cases {
        let generated = generate_sid(&tool, cwd, HOME, "/unused", instance)?;
        let parsed = parse_sid(&generated);
        assert_eq!(
            parsed.map(|p| (p.tool, p.instance_id)),
            Some((tool.as_str(), instance)),
            "往返应保留工具名与实例号：{generated:?}"
        );
        assert_eq!(
            generate_sid(&tool, cwd, HOME, "/unused", instance)?,
            generated,
            "相同输入应生成相同 SID"
        );
    }
    // 生成与解析共用工具名字节长度：逐项核对 Lua 截取后的哈希长度。
    for (bytes, digits) in [
        (15, 1),
        (16, 0),
        (17, 64),
        (18, 63),
        (80, 1),
        (81, 0),
        (82, 0),
    ] {
        let tool = "a".repeat(bytes);
        let generated = generate_sid(&tool, "/tmp/x", HOME, "/unused", None)?;
        assert_eq!(
            parse_sid(&generated).map(|p| p.hash.len()),
            Some(digits),
            "工具名 {bytes} 字节的生成哈希长度"
        );
    }
    Ok(())
}

#[test]
fn generate_sid_passes_invalid_instance_through_like_go() -> Result<(), GenerateSidError> {
    // Go 的 SID 不校验 instanceID，非空即原样拼接；随后 Parse 拒绝这些结果。
    for instance in [
        "ABCDEF12",
        "bad_iid",
        "a947bb9",
        "a947bb911",
        "dead beef",
        "deadbeef ",
    ] {
        let generated = generate_sid(
            "codex",
            "/home/r/Scripts/sidekick.nvim",
            HOME,
            "/unused",
            Some(instance),
        )?;
        assert!(
            generated.ends_with(&format!(" {instance}")),
            "无效实例号应原样拼接：{generated:?}"
        );
        assert_eq!(
            parse_sid(&generated),
            None,
            "无效实例号的结果应被解析拒绝：{generated:?}"
        );
    }
    // 空实例字段与不带实例号相同，且结果可解析。
    let without = generate_sid("codex", "/tmp/x", HOME, "/unused", None)?;
    let empty = generate_sid("codex", "/tmp/x", HOME, "/unused", Some(""))?;
    assert_eq!(empty, without, "Some(\"\") 应等价于 Go 的空字符串实例号");
    assert_eq!(
        parse_sid(&empty).map(|p| p.instance_id),
        Some(None),
        "空实例号结果应解析为无实例号"
    );
    // 工具名本身不做校验（仅判空）：含空格的工具名原样生成，结果不可解析。
    let spaced = generate_sid("a b", "/tmp/x", HOME, "/unused", None)?;
    assert_eq!(parse_sid(&spaced), None, "含空格工具名的生成结果不可解析");
    Ok(())
}

#[test]
fn generate_sid_rejects_missing_tool_and_bad_cwd_inputs() {
    use GenerateSidError::*;
    assert_eq!(
        generate_sid("", "/tmp/x", HOME, "/unused", None),
        Err(EmptyTool),
        "空工具名应失败"
    );
    assert_eq!(
        generate_sid("", "", "", "", None),
        Err(EmptyTool),
        "工具名判空优先于 cwd，与 Go 一致"
    );
    for (cwd, home, base, expected) in [
        ("", HOME, "/unused", Normalize(NormalizeCwdError::EmptyCwd)),
        ("~", "", "/unused", Normalize(NormalizeCwdError::EmptyHome)),
        (
            "app/server",
            HOME,
            "",
            Normalize(NormalizeCwdError::EmptyCurrentDir),
        ),
        (
            "app/server",
            HOME,
            "relative",
            Normalize(NormalizeCwdError::RelativeCurrentDir),
        ),
    ] {
        assert_eq!(
            generate_sid("codex", cwd, home, base, None),
            Err(expected),
            "cwd = {cwd:?} 应透传路径规整错误"
        );
    }
}
