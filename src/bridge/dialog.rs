//! 交互式 TUI 弹窗识别（对照基线 `dialog_parser.go`）。
//!
//! 终端快照只用来判断「当前是否有一个二级弹窗/选择器打开」，并把它解析成结构化
//! [`InteractiveDialog`]：`/model`、`/thinking`、`/settings`、权限确认与选项菜单。
//! 正常聊天时返回 `None`，**绝不**把原始终端文本喂进消息或草稿流。

use regex::Regex;

use crate::frames::{InteractiveDialog, InteractiveDialogOption};

/// 只保留底部这么多行：弹窗总是停靠在下方。
const BOTTOM_WINDOW_LINES: usize = 40;

/// ANSI 转义（CSI / OSC / 单字符）。编译失败视为「没有匹配器」。
static ANSI_RE: std::sync::LazyLock<Option<Regex>> = std::sync::LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]").ok()
});

/// 分页指示（`(1/3)`）。
static SCROLL_RE: std::sync::LazyLock<Option<Regex>> =
    std::sync::LazyLock::new(|| Regex::new(r"^\(([0-9]+/[0-9]+)\)$").ok());

/// 有序选项行（`1. Option` / `2) Option`）。
static NUMBERED_RE: std::sync::LazyLock<Option<Regex>> =
    std::sync::LazyLock::new(|| Regex::new(r"^([0-9]+)[.)][ \t]+(.+)$").ok());

fn is_scroll(text: &str) -> bool {
    SCROLL_RE
        .as_ref()
        .map(|regex| regex.is_match(text))
        .unwrap_or(false)
}

/// 识别交互式弹窗；正常聊天态返回 `None`。
pub fn detect_interactive_dialog(tool: &str, raw_ansi: &[u8]) -> Option<InteractiveDialog> {
    if raw_ansi.is_empty() {
        return None;
    }
    let lines = strip_dialog_ansi(raw_ansi);
    if lines.is_empty() {
        return None;
    }
    let tool_norm = match tool.trim().to_lowercase().as_str() {
        "agy" => "antigravity".to_owned(),
        other => other.to_owned(),
    };
    let window = if lines.len() > BOTTOM_WINDOW_LINES {
        &lines[lines.len() - BOTTOM_WINDOW_LINES..]
    } else {
        &lines[..]
    };

    if (tool_norm == "pi" || has_pi_dialog_signature(window))
        && let Some(dialog) = parse_pi_bordered_dialog(window)
    {
        return Some(dialog);
    }
    parse_generic_interactive_dialog(&tool_norm, window)
}

/// 只去掉 ANSI 转义（保留原始换行）。
pub fn strip_ansi(text: &str) -> String {
    match ANSI_RE.as_ref() {
        Some(regex) => regex.replace_all(text, "").into_owned(),
        None => text.to_owned(),
    }
}

/// 去掉 ANSI 转义、按行切分、只保留最后一个 `\r` 之后的内容。
pub fn strip_dialog_ansi(raw_ansi: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw_ansi);
    let clean = match ANSI_RE.as_ref() {
        Some(regex) => regex.replace_all(&text, "").into_owned(),
        None => text.into_owned(),
    };
    let clean = clean.replace("\r\n", "\n");
    let mut out: Vec<String> = clean
        .split('\n')
        .map(|line| match line.rfind('\r') {
            Some(index) => line[index + 1..].trim_end_matches([' ', '\t']).to_owned(),
            None => line.trim_end_matches([' ', '\t']).to_owned(),
        })
        .collect();
    while out
        .last()
        .map(|line| line.trim().is_empty())
        .unwrap_or(false)
    {
        out.pop();
    }
    out
}

/// 是否是装饰性横线（至少 6 个制表符，且没有别的内容）。
pub fn is_dialog_rule_line(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    const RULE_CHARS: &str = "─━═-_╭╮╰╯┌┐└┘";
    let mut rules = 0;
    for ch in text.chars() {
        if RULE_CHARS.contains(ch) {
            rules += 1;
        } else if ch != ' ' && ch != '\t' {
            return false;
        }
    }
    rules >= 6
}

fn has_pi_dialog_signature(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        let low = line.trim().to_lowercase();
        low.contains("only showing models from configured providers")
            || low.contains("cycles thinking levels in-session")
            || low.contains("enter/space to change")
            || (low.contains("to select") && low.contains("to cancel"))
            || (low.contains("scope:") && low.contains("all") && low.contains("scoped"))
            || (low.contains("tab scope") && low.contains("scoped"))
    })
}

/// 输入框提示（`❯`）上下都是横线，说明是空闲的 chat 输入区而不是弹窗。
fn has_pi_idle_composer_prompt(lines: &[String], from_index: isize) -> bool {
    let start = if from_index < 0 {
        0
    } else {
        from_index as usize
    };
    for index in start..lines.len() {
        let trimmed = lines[index].trim();
        if trimmed != "❯" && !trimmed.starts_with("❯ ") {
            continue;
        }
        let mut has_rule_above = false;
        let lower = index.saturating_sub(3);
        for back in (lower..index).rev() {
            let previous = lines[back].trim();
            if previous.is_empty() {
                continue;
            }
            has_rule_above = is_dialog_rule_line(previous);
            break;
        }
        let mut has_rule_below = false;
        for next in lines.iter().skip(index + 1).take(3) {
            let next = next.trim();
            if next.is_empty() {
                continue;
            }
            has_rule_below = is_dialog_rule_line(next);
            break;
        }
        if has_rule_above && has_rule_below {
            return true;
        }
    }
    false
}

/// 只取左侧栏（弹窗右侧可能是别的分栏），保留缩进。
fn split_left_column_preserve_indent(raw: &str) -> String {
    let trimmed = raw.trim_start_matches([' ', '\t']);
    if let Some(rest) = trimmed.strip_prefix('│') {
        let stripped = rest.trim_end_matches([' ', '\t', '│']);
        if let Some(index) = stripped.find('│') {
            let left = &stripped[..index];
            if !left.trim().is_empty() {
                return left.to_owned();
            }
            return String::new();
        }
        return stripped.to_owned();
    }
    if let Some(index) = raw.find('│') {
        let left = &raw[..index];
        if !left.trim().is_empty() {
            return left.to_owned();
        }
        return String::new();
    }
    raw.to_owned()
}

/// Pi 底部状态栏（`… 0%/1.0M`），不属于弹窗内容。
fn is_pi_footer_status_line(text: &str) -> bool {
    let low = text.trim().to_lowercase();
    if low.is_empty() {
        return false;
    }
    if low.contains("%/") && low.contains('·') {
        return true;
    }
    low.contains("· ●") || low.contains("adhd on") || low.contains("adhd off")
}

/// 光标前缀。
const CURSORS: [&str; 4] = ["→ ", "❯ ", "› ", "▸ "];

fn starts_with_cursor(text: &str) -> bool {
    text.starts_with("→") || text.starts_with('❯') || text.starts_with('›') || text.starts_with('▸')
}

fn parse_pi_bordered_dialog(lines: &[String]) -> Option<InteractiveDialog> {
    // 从下往上找「确认/取消」提示，它是弹窗打开的证据。
    let mut hint_index: Option<usize> = None;
    let mut hint_text = String::new();
    for index in (0..lines.len()).rev() {
        let trimmed = lines[index].trim();
        let low = trimmed.to_lowercase();
        if (low.contains("to select") && low.contains("to cancel"))
            || (low.contains("enter")
                && low.contains("esc")
                && (low.contains("select")
                    || low.contains("confirm")
                    || low.contains("cancel")
                    || low.contains("change")))
            || low.contains("enter/space to change")
            || low.contains("↑↓ navigate")
            || low.contains("esc to abandon")
        {
            hint_index = Some(index);
            hint_text = trimmed.to_owned();
            break;
        }
    }

    let mut end_index = hint_index.unwrap_or_default();
    if hint_index.is_some() && has_pi_idle_composer_prompt(lines, end_index as isize + 1) {
        return None;
    }
    if hint_index.is_none() {
        // 提示行被视口裁掉时的 80x24 回退：找锚点行。
        let mut anchor_index: Option<usize> = None;
        for index in (0..lines.len()).rev() {
            let low = split_left_column_preserve_indent(&lines[index])
                .trim()
                .to_lowercase();
            if low.contains("only showing models from configured providers")
                || (low.contains("scope:") && low.contains("scoped"))
                || (low.contains("tab scope") && low.contains("scoped"))
                || low.contains("cycles thinking levels")
                || low == "thinking level"
            {
                anchor_index = Some(index);
                break;
            }
        }
        let anchor_index = anchor_index?;
        if has_pi_idle_composer_prompt(lines, anchor_index as isize + 1) {
            return None;
        }
        end_index = lines.len();
        for index in (anchor_index + 1..lines.len()).rev() {
            let trimmed = lines[index].trim();
            if trimmed.is_empty()
                || is_dialog_rule_line(trimmed)
                || is_pi_footer_status_line(trimmed)
            {
                end_index = index;
            } else if end_index < lines.len() {
                break;
            }
        }
        hint_text = "Enter 选择 · Esc 取消".to_owned();
    }

    // 往上看这个块的上边框。
    let mut start_index = 0;
    let mut found_top_border = false;
    if end_index > 0 {
        for index in (0..end_index).rev() {
            if is_dialog_rule_line(lines[index].trim()) {
                start_index = index + 1;
                found_top_border = true;
                break;
            }
        }
    }
    if hint_index.is_none() && !found_top_border {
        return None;
    }
    let end_index = end_index.min(lines.len());
    if start_index >= end_index {
        return None;
    }
    let block = &lines[start_index..end_index];

    let mut kind = "select".to_owned();
    let mut title = "选择项".to_owned();
    let mut subtitle = String::new();
    let mut query = String::new();
    let mut searchable = false;
    let mut no_matches = false;

    let hint_low = hint_text.to_lowercase();
    if hint_low.contains("enter/space to change") {
        kind = "settings".to_owned();
        title = "会话设置".to_owned();
        searchable = true;
    }
    let mut has_cursor_row = false;
    for raw in block {
        let trimmed = split_left_column_preserve_indent(raw);
        let trimmed = trimmed.trim();
        if CURSORS.iter().any(|cursor| trimmed.starts_with(cursor)) {
            has_cursor_row = true;
            break;
        }
    }

    let mut options: Vec<InteractiveDialogOption> = Vec::new();
    let mut selected_index: i32 = -1;
    let mut footer_reached = false;

    for raw in block {
        let column = split_left_column_preserve_indent(raw);
        let trimmed = column.trim();
        if trimmed.is_empty() || is_dialog_rule_line(trimmed) || is_pi_footer_status_line(trimmed) {
            continue;
        }
        let low = trimmed.to_lowercase();

        // 选项开始之前的元信息。
        if options.is_empty() {
            if low.contains("only showing models from configured providers")
                || (low.contains("scope:") && low.contains("scoped"))
            {
                kind = "model".to_owned();
                title = "选择模型".to_owned();
                searchable = true;
                continue;
            }
            if low.contains("select model") || low.contains("choose a model") {
                kind = "model".to_owned();
                title = "选择模型".to_owned();
                continue;
            }
            if low.contains("tab") && low.contains("scope") {
                kind = "model".to_owned();
                title = "选择模型".to_owned();
                searchable = true;
                continue;
            }
            if low == "thinking level" {
                kind = "thinking".to_owned();
                title = "思考强度".to_owned();
                searchable = true;
                continue;
            }
            if low.contains("cycles thinking levels") {
                kind = "thinking".to_owned();
                title = "思考强度".to_owned();
                searchable = true;
                continue;
            }
        }

        if low.starts_with("model name:")
            || low.starts_with("model catalogs refreshed")
            || low.starts_with("refreshing model catalogs")
        {
            if (low.starts_with("model name:") || low.starts_with("refreshing model catalogs"))
                && subtitle.is_empty()
            {
                subtitle = trimmed.to_owned();
            }
            if !options.is_empty() {
                footer_reached = true;
            }
            continue;
        }
        if low.starts_with("no matching") {
            no_matches = true;
            subtitle = "没有匹配的选项".to_owned();
            footer_reached = true;
            continue;
        }
        if is_scroll(trimmed) {
            subtitle = trimmed.to_owned();
            if !options.is_empty() {
                footer_reached = true;
            }
            continue;
        }

        // 搜索输入行（`> query` 或 `>`）。
        if trimmed == ">" || trimmed.starts_with("> ") {
            searchable = true;
            query = trimmed.trim_start_matches('>').trim().to_owned();
            continue;
        }

        if footer_reached {
            continue;
        }

        // 上一行模型名换行后的续行（例如单独的 `default`）：跳过。
        if !options.is_empty() && !column.starts_with(' ') && !starts_with_cursor(trimmed) {
            continue;
        }

        let mut option_kind = kind.clone();
        if option_kind == "select" && (searchable || has_cursor_row) {
            option_kind = "settings".to_owned();
        }
        if let Some(option) = parse_option_row(&column, &option_kind) {
            if option.selected && selected_index < 0 {
                selected_index = options.len() as i32;
            }
            options.push(option);
            continue;
        }

        if title == "选择项" && options.is_empty() && !low.starts_with("type something") {
            title = trimmed.to_owned();
        }
    }

    if options.is_empty() {
        if hint_index.is_none()
            && !has_cursor_row
            && (!searchable || (!no_matches && query.is_empty()))
        {
            return None;
        }
        if searchable && (no_matches || !query.is_empty()) {
            return Some(InteractiveDialog {
                open: true,
                kind,
                title,
                subtitle,
                query,
                options: Vec::new(),
                selected_index: 0,
                hint: hint_text,
                searchable: true,
            });
        }
        return None;
    }
    if hint_index.is_none() && !has_cursor_row {
        return None;
    }
    if selected_index < 0 {
        selected_index = 0;
        options[0].selected = true;
    }
    Some(InteractiveDialog {
        open: true,
        kind,
        title,
        subtitle,
        query,
        options,
        selected_index,
        hint: hint_text,
        searchable,
    })
}

fn parse_generic_interactive_dialog(tool: &str, lines: &[String]) -> Option<InteractiveDialog> {
    // 必须有底部确认/导航提示，聊天正文里出现 "thinking level" 之类不会误判。
    let mut anchor_index: Option<usize> = None;
    let mut kind = "menu".to_owned();
    let mut title = String::new();
    let mut hint = String::new();
    let mut searchable = false;

    for index in (0..lines.len()).rev() {
        let trimmed = lines[index].trim();
        let low = trimmed.to_lowercase();
        if (low.contains("enter") && low.contains("esc"))
            || low.contains("press enter to confirm")
            || low.contains("enter to select")
            || low.contains("enter to confirm")
            || low.contains("↑↓")
            || low.contains("↑/↓")
        {
            hint = trimmed.to_owned();
            anchor_index = Some(index);
            break;
        }
    }
    let anchor_index = anchor_index?;
    if tool == "pi" && has_pi_idle_composer_prompt(lines, anchor_index as isize + 1) {
        return None;
    }

    let scan_end = anchor_index;
    let scan_start = scan_end.saturating_sub(22);

    // 显式标题（Claude/Codex/Devin/Agy），忽略右侧分栏。
    let mut title_index: Option<usize> = None;
    if scan_end > 0 {
        for index in (scan_start..scan_end).rev() {
            let trimmed = split_left_column_preserve_indent(&lines[index]);
            let trimmed = trimmed.trim();
            if trimmed.is_empty() {
                continue;
            }
            let low = trimmed.to_lowercase();
            if low == "select model"
                || low == "choose a model"
                || low == "models"
                || low.starts_with("select model ")
            {
                kind = "model".to_owned();
                title = "选择模型".to_owned();
                title_index = Some(index);
            } else if low == "thinking level"
                || low == "reasoning effort"
                || low.starts_with("select thinking")
                || low.starts_with("select reasoning")
            {
                kind = "thinking".to_owned();
                title = "思考强度".to_owned();
                title_index = Some(index);
            } else if low.contains("do you want to proceed")
                || low.contains("do you want to allow")
                || low.contains("do you want to make this edit")
                || low.contains("approve this command")
                || low.contains("permission required")
            {
                kind = "permission".to_owned();
                title = trimmed.to_owned();
                title_index = Some(index);
            }
            if title_index.is_some() {
                break;
            }
        }
    }

    let mut block_start = scan_start;
    if let Some(title_index) = title_index {
        block_start = title_index + 1;
    } else if scan_end > 0 {
        for index in (scan_start..scan_end).rev() {
            if is_dialog_rule_line(lines[index].trim()) && index < scan_end - 1 {
                block_start = index + 1;
                break;
            }
        }
    }

    let mut options: Vec<InteractiveDialogOption> = Vec::new();
    let mut selected_index: i32 = -1;
    let mut query = String::new();

    let scan_block = lines.get(block_start..scan_end).unwrap_or_default();
    for line in scan_block {
        let column = split_left_column_preserve_indent(line);
        let trimmed = column.trim();
        if trimmed.is_empty() || is_dialog_rule_line(trimmed) {
            continue;
        }
        let low = trimmed.to_lowercase();
        if low.starts_with("search:") || low.starts_with("filter:") {
            searchable = true;
            if let Some(position) = trimmed.find(':') {
                query = trimmed[position + 1..].trim().to_owned();
            }
            continue;
        }
        if let Some(option) = parse_option_row(&column, &kind) {
            if option.selected && selected_index < 0 {
                selected_index = options.len() as i32;
            }
            options.push(option);
            continue;
        }
        if title.is_empty() && options.is_empty() {
            title = trimmed.to_owned();
        }
    }

    if options.len() < 2 {
        return None;
    }
    if selected_index < 0 {
        selected_index = 0;
        options[0].selected = true;
    }
    if title.is_empty() {
        title = "交互选择".to_owned();
    }
    Some(InteractiveDialog {
        open: true,
        kind,
        title,
        subtitle: String::new(),
        query,
        options,
        selected_index,
        hint,
        searchable,
    })
}

fn parse_option_row(raw: &str, kind: &str) -> Option<InteractiveDialogOption> {
    // 保留缩进信息：区分缩进列表行与标题行。
    let clean = raw.trim().trim_matches('│').trim();
    if clean.is_empty() {
        return None;
    }

    let mut selected = false;
    let mut rest = clean;
    for cursor in ["→ ", "❯ ", "› ", "▸ ", "> "] {
        if let Some(stripped) = rest.strip_prefix(cursor) {
            selected = true;
            rest = stripped.trim();
            break;
        }
    }

    let mut current = false;
    if let Some(stripped) = rest.strip_prefix("✓ ").or_else(|| rest.strip_prefix("✔ ")) {
        current = true;
        rest = stripped.trim();
    }

    let mut numbered = false;
    if let Some(captures) = NUMBERED_RE.as_ref().and_then(|regex| regex.captures(rest))
        && let Some(payload) = captures.get(2)
    {
        numbered = true;
        rest = payload.as_str().trim();
    }

    let is_indented = raw.starts_with("  ")
        || raw
            .trim()
            .strip_prefix('│')
            .map(|rest| rest.starts_with("  "))
            .unwrap_or(false);
    let allow_indented = is_indented && matches!(kind, "model" | "thinking" | "settings");
    if !selected && !current && !numbered && !allow_indented {
        return None;
    }
    if rest.is_empty() {
        return None;
    }
    // 误缩进的提示/页脚/搜索行。
    let low = rest.to_lowercase();
    if low.contains("to select")
        || low.contains("to cancel")
        || low.contains("esc to ")
        || low.contains("enter to ")
        || low.contains("enter/space to ")
        || low.starts_with("model name:")
        || low.starts_with("model catalogs ")
        || low.starts_with("no matching")
        || is_scroll(rest)
    {
        return None;
    }

    let mut rest = rest.to_owned();
    if low.contains("(current)") {
        current = true;
        rest = rest.replace("(current)", "").trim().to_owned();
    }

    let (label, description) = split_option_label_and_description(&rest, kind);
    if label.is_empty() {
        return None;
    }
    Some(InteractiveDialogOption {
        label,
        description,
        selected,
        current,
    })
}

fn split_option_label_and_description(rest: &str, kind: &str) -> (String, String) {
    // Pi ModelSelector：`deepseek/… [commandcode] · default`
    if kind == "model"
        && let Some(position) = rest.find('[')
        && position > 0
    {
        return (
            rest[..position].trim().to_owned(),
            rest[position..].trim().to_owned(),
        );
    }
    // 列对齐的描述（≥2 个空格）。
    if let Some(position) = rest.find("  ")
        && position > 0
    {
        return (
            rest[..position].trim().to_owned(),
            rest[position..].trim().to_owned(),
        );
    }
    (rest.trim().to_owned(), String::new())
}
