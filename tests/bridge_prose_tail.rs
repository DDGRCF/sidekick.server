//! 终端散文尾部提取与 Antigravity 活动状态。
#![forbid(unsafe_code)]

use sidekick_core::bridge::prose_tail::{
    collapse_space, extract_antigravity_live_status, extract_devin_prose_tail, is_rule_line,
    is_spinner_glyph,
};

#[test]
fn collapse_and_line_helpers() {
    assert_eq!(collapse_space("  a   b\tc "), "a b c");
    // 盲文空格不是 Unicode 空白，基线同样保留。
    assert_eq!(collapse_space("\u{2800}\u{2801} x"), "\u{2800}\u{2801} x");
    assert!(is_rule_line("──────────"));
    assert!(!is_rule_line("─────"));
    assert!(is_spinner_glyph("⠋⠙⠹"));
    assert!(!is_spinner_glyph("⠋ x"));
    assert!(!is_spinner_glyph(""));
}

#[test]
fn devin_tail_extracts_prose_and_status() {
    let capture = r#" ❭ 帮我把这个函数改成异步

 把函数改成 async，并去掉阻塞调用。
 顺便补一条测试。

 ◆ read src/lib.rs
⠋ Thinking · 1m 59s … esc twice to interrupt
───────── Devin ─
❭ Guide Devin while it works
─────────
"#;
    let tail = extract_devin_prose_tail(capture);
    assert_eq!(
        tail.text,
        "把函数改成 async，并去掉阻塞调用。\n顺便补一条测试。"
    );
    assert_eq!(tail.status, "⠋ Thinking · 1m 59s … esc twice to interrupt");
}

#[test]
fn devin_tail_stays_silent_without_anchor() {
    // 没有输入框占位符：完全空结果。
    let no_input = extract_devin_prose_tail("  一些滚动内容\n◆ read\n");
    assert_eq!(no_input.text, "");
    assert_eq!(no_input.status, "");

    // 有页脚但没有提示回显：只报状态，不猜散文。
    let no_anchor = extract_devin_prose_tail(
        "正文不应被取用\n⠋ Compacting · 3s\n────────────\n❭ Guide Devin while it works\n",
    );
    assert_eq!(no_anchor.text, "");
    assert!(no_anchor.status.contains("Compacting"));
}

#[test]
fn devin_tail_drops_short_noise() {
    let capture = " ❭ 问题\n\n x\n──────────\n❭ Guide Devin while it works\n──────────\n";
    let tail = extract_devin_prose_tail(capture);
    assert_eq!(tail.text, "", "少于 4 个字符视为渲染残留");
}

#[test]
fn antigravity_status_reads_spinner_and_bullets() {
    let running = r#"● Running command… 1s
──────
>
──────
esc to cancel
"#;
    assert_eq!(
        extract_antigravity_live_status(running),
        "Running command… 1s"
    );

    let spinner = "⠋ Writing src/main.rs\n──────\n❯\n──────\nesc to interrupt\n";
    assert_eq!(
        extract_antigravity_live_status(spinner),
        "Writing src/main.rs"
    );

    // 空闲屏幕（没有进行中页脚）必须返回空串。
    let idle = "● Done\n──────────\n>\n──────────\n";
    assert_eq!(extract_antigravity_live_status(idle), "");
    assert_eq!(extract_antigravity_live_status(""), "");

    // 有页脚但没有可读活动：给通用兜底文案。
    let unknown = "──────\nfiglet\n──────\nesc to cancel\n";
    assert_eq!(extract_antigravity_live_status(unknown), "工作中…");

    // 忽略选择器页脚（enter to select）。
    let selector = "● Running\nEnter to select · esc to cancel\n";
    assert_eq!(extract_antigravity_live_status(selector), "");
}
