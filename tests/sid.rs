//! SID 路径规整与解析的 P1.1 对照测试。
//!
//! 对照 Go 基线 `internal/sid/sid.go` 与 `sid_test.go`，只覆盖路径规整和
//! SID 解析，不生成哈希。虚拟 home 与相对路径基准均显式注入样本值，
//! 不依赖执行机器的真实目录，也不创建样本路径。
#![forbid(unsafe_code)]

use sidekick_core::sid::{NormalizeCwdError, normalize_cwd, parse_sid};

const BASE: &str = "/home/r/Scripts/sidekick.nvim/app/server";
const HOME: &str = "/home/r";

#[test]
fn normalize_cwd_matches_fixture_vectors() -> Result<(), NormalizeCwdError> {
    // 与 fixtures/sid/vectors.json 的 8 条 cwd 向量逐项对应。P1.2 接入 JSON 后直接读样本。
    let cases = [
        (
            "/home/r/Scripts/sidekick.nvim",
            "/home/r/Scripts/sidekick.nvim",
        ),
        (
            "/home/r/Scripts/sidekick.nvim/",
            "/home/r/Scripts/sidekick.nvim",
        ),
        (
            "/home/r/Scripts/./sidekick.nvim/../sidekick.nvim",
            "/home/r/Scripts/sidekick.nvim",
        ),
        (
            "/tmp/nvim.r/FM0agT/0/dir with spaces",
            "/tmp/nvim.r/FM0agT/0/dir with spaces",
        ),
        (
            "/tmp/nvim.r/FM0agT/0/dïr-ünïcode",
            "/tmp/nvim.r/FM0agT/0/dïr-ünïcode",
        ),
        ("~/Scripts/sidekick.nvim", "/home/r/Scripts/sidekick.nvim"),
        ("/tmp/../tmp/./x", "/tmp/x"),
        (
            "app/server",
            "/home/r/Scripts/sidekick.nvim/app/server/app/server",
        ),
    ];
    for (cwd, expected) in cases {
        assert_eq!(normalize_cwd(cwd, HOME, BASE)?, expected, "cwd = {cwd:?}");
    }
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
