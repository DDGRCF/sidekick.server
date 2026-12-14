//! 交互式弹窗识别：Pi 选择器、通用权限/模型菜单、误判防护。
#![forbid(unsafe_code)]

use sidekick_core::bridge::dialog::{detect_interactive_dialog, strip_dialog_ansi};
use sidekick_core::frames::InteractiveDialog;

type TResult = Result<(), Box<dyn std::error::Error>>;

/// 识别并断言存在弹窗。
fn detect(tool: &str, screen: &str) -> Result<InteractiveDialog, Box<dyn std::error::Error>> {
    detect_interactive_dialog(tool, screen.as_bytes())
        .ok_or_else(|| format!("应识别 {tool} 弹窗").into())
}

#[test]
fn pi_model_and_thinking_selectors() -> TResult {
    let pi_model = r#"────────────────────────────────────────────────────────────────────────
Only showing models from configured providers. Use /login to add providers.

> deep

→ ✓ deepseek/deepseek-v4.1-flash [commandcode] · default
    claude-sonnet-4 [anthropic]
    gpt-5.4 [openai]
  (1/12)

  Enter to select · Ctrl+S to set as default · Esc to cancel
────────────────────────────────────────────────────────────────────────
"#;
    let dialog = detect("pi", pi_model)?;
    assert!(dialog.open);
    assert_eq!(dialog.kind, "model");
    assert_eq!(dialog.title, "选择模型");
    assert!(dialog.searchable);
    assert_eq!(dialog.query, "deep");
    assert_eq!(dialog.options.len(), 3, "选项：{:?}", dialog.options);
    assert_eq!(dialog.selected_index, 0);
    assert_eq!(dialog.options[0].label, "deepseek/deepseek-v4.1-flash");
    assert!(dialog.options[0].current);
    assert_eq!(dialog.options[0].description, "[commandcode] · default");

    let pi_thinking = r#"──────────────────────────────────────────────
Thinking Level

Shift+Tab cycles thinking levels in-session

>

    off       No reasoning
→ ✓ high      Deep reasoning (~16k tokens) · default
    max       Maximum reasoning

  Enter to select · Ctrl+S to set as default · Esc to cancel
──────────────────────────────────────────────
"#;
    let dialog = detect("pi", pi_thinking)?;
    assert_eq!(dialog.kind, "thinking");
    assert_eq!(dialog.selected_index, 1);
    assert_eq!(dialog.options.len(), 3, "选项：{:?}", dialog.options);
    Ok(())
}

#[test]
fn generic_permission_and_model_menus() -> TResult {
    let claude_perm = r#"Do you want to proceed?
❯ 1. Yes
  2. Yes, and don't ask again
  3. No
Enter to confirm · Esc to cancel
"#;
    let dialog = detect("claude", claude_perm)?;
    assert_eq!(dialog.kind, "permission");
    assert_eq!(dialog.options.len(), 3, "选项：{:?}", dialog.options);
    assert_eq!(dialog.selected_index, 0);

    let codex_model = r#"Select Model and Effort
  1. gpt-5.4 (current)
› 2. gpt-5.3-codex
Press enter to confirm or esc to go back
"#;
    let dialog = detect("codex", codex_model)?;
    assert_eq!(dialog.kind, "model");
    assert_eq!(dialog.selected_index, 1);
    assert!(dialog.options[0].current);

    let agy_menu = r#"Select model
→ 1. gemini-3-pro (current)
  2. gemini-3-flash
Enter to select · Esc to cancel
"#;
    let dialog = detect("agy", agy_menu)?;
    assert_eq!(dialog.kind, "model");
    assert_eq!(dialog.options.len(), 2);

    let devin_menu = r#"Choose a model
› 1. devin-swe
  2. claude-opus-4
↑↓ navigate · enter to confirm · esc to cancel
"#;
    let dialog = detect("devin", devin_menu)?;
    assert_eq!(dialog.kind, "model");
    assert_eq!(dialog.options.len(), 2);

    // 正常聊天界面绝不能误判。
    let normal = "› 帮我看下代码\n● 这里有 2 个文件：\n  1. main.go\n  2. server.go\n› \n";
    assert!(detect_interactive_dialog("codex", normal.as_bytes()).is_none());
    Ok(())
}

#[test]
fn clipped_pi_viewport_and_settings() -> TResult {
    let clipped = r#"────────────────────────────────────────────────────────────────────────────────

Scope: all | scoped
tab scope (all/scoped)

>

    gpt-6-astra [openai-codex]
    minimax/minimax-m3.1-flash [commandcode]
→ ✓ deepseek/deepseek-v4.1-flash (DeepSeek V4.1 Flash (latest)) [commandcode] ·
default
    meta/muse-spark-1.3-contributor [commandcode]

  Model Name: DeepSeek V4.1 Flash (latest)

  Model catalogs refreshed.
  deepseek/deepseek-v4.1-flash ◕ high · ░░░░░░░░░░ 0%/1.0M
"#;
    let dialog = detect("pi", clipped)?;
    assert_eq!(dialog.kind, "model");
    assert!(dialog.searchable);
    assert_eq!(
        dialog.options.len(),
        4,
        "页脚行不能计入选项：{:?}",
        dialog.options
    );
    assert_eq!(dialog.selected_index, 2);

    let empty_search = r#"────────────────────────────────────────────────────────────────────────────────

Scope: all | scoped
tab scope (all/scoped)

> zzz-nonexistent

  No matching models

  Model catalogs refreshed.

  Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel
────────────────────────────────────────────────────────────────────────────────
"#;
    let dialog = detect("pi", empty_search)?;
    assert!(dialog.searchable);
    assert_eq!(dialog.query, "zzz-nonexistent");
    assert!(dialog.options.is_empty());

    let settings = r#"────────────────────────────────────────────────────────────────────────────────
>

→ Auto-compact                      true
  Auto-resize images                true
  Block images                      false
  (1/33)

  Automatically compact context when it gets too large

  Type to search · Enter/Space to change · Esc to cancel
────────────────────────────────────────────────────────────────────────────────
"#;
    let dialog = detect("pi", settings)?;
    assert_eq!(dialog.kind, "settings");
    assert_eq!(dialog.options.len(), 3);
    assert_eq!(dialog.selected_index, 0);
    assert_eq!(dialog.options[1].label, "Auto-resize images");
    assert_eq!(dialog.options[1].description, "true");
    Ok(())
}

#[test]
fn chat_prose_never_opens_dialog() {
    // 正文里讨论思考级别 + 有序列表，下面还有空闲输入框。
    let prose_with_list = r#"关于模型切换，我们需要对齐以下两项思考强度 (thinking level) 策略：
  1. 保留 high 作为默认 reasoning effort
  2. 切换模型时按模型能力自动裁剪 thinking level

────────────────────────────────────────────────────────────────────────────────
❯
────────────────────────────────────────────────────────────────────────────────
  deepseek/deepseek-v4.1-flash ◕ high · ░░░░░░░░░░ 0%/1.0M
"#;
    assert!(detect_interactive_dialog("pi", prose_with_list.as_bytes()).is_none());

    let quoted_docs = r#"说明文档里写了：
Thinking Level
Shift+Tab cycles thinking levels in-session
  1. off
  2. high

────────────────────────────────────────────────────────────────────────────────
❯ 好的
────────────────────────────────────────────────────────────────────────────────
"#;
    assert!(detect_interactive_dialog("pi", quoted_docs.as_bytes()).is_none());

    let quoted_hint = r#"弹窗底部提示为 Enter to select · Esc to cancel：
  1. 选项一
  2. 选项二
────────────────────────────────────────────────────────────────────────────────
❯
────────────────────────────────────────────────────────────────────────────────
"#;
    assert!(detect_interactive_dialog("pi", quoted_hint.as_bytes()).is_none());
}

#[test]
fn split_pane_preview_is_not_misclassified() {
    let split = r#"  是否同步下线默认配置？                           │  ## 说明预览
  ❯ 1. 只下线默认条目                              │  注意 thinking level 与
    2. 彻底移除代码                                │  reasoning effort 保持不变
────────────────────────────────────────────────────────────────────────────────
 Enter to select · ↑/↓ to navigate · n to add notes · Tab to switch questions · Esc to cancel
"#;
    if let Some(dialog) = detect_interactive_dialog("pi", split.as_bytes()) {
        assert_ne!(dialog.kind, "thinking", "右侧预览不能把问题误判为思考强度");
    }
}

#[test]
fn boxed_dialog_with_blank_footer_line() -> TResult {
    let boxed = r#"────────────────────────────────────────────────────────────────────────────────
│ Thinking Level                                                               │
│ → ✓ high       Deep reasoning                                                │
│     medium     Balanced                                                      │
│     low        Fast                                                          │
────────────────────────────────────────────────────────────────────────────────

deepseek/deepseek-v4.1-flash • high                                    0%/1.0M
"#;
    let dialog = detect("pi", boxed)?;
    assert_eq!(dialog.options.len(), 3, "选项：{:?}", dialog.options);
    Ok(())
}

#[test]
fn ansi_injection_is_stripped_before_parsing() -> TResult {
    // 颜色/光标控制应被剥掉，只剩文本。
    let with_ansi = "\x1b[1mDo you want to proceed?\x1b[0m\r\n\x1b[2K❯ 1. Yes\r\n  2. No\r\nEnter to confirm · Esc to cancel\r\n";
    let dialog = detect("claude", with_ansi)?;
    assert_eq!(dialog.kind, "permission");
    assert_eq!(dialog.options.len(), 2);
    let lines = strip_dialog_ansi(with_ansi.as_bytes());
    assert_eq!(lines[0], "Do you want to proceed?");
    Ok(())
}

#[test]
fn empty_input_returns_none() {
    assert!(detect_interactive_dialog("pi", b"").is_none());
    assert!(detect_interactive_dialog("pi", b"\n\n\n").is_none());
}
