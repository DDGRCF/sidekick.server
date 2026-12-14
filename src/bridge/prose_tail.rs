//! 终端散文尾部提取（对照基线 `prose_tail.go`）。
//!
//! Devin 这类滚动区域 TUI 只在轮次片段结束时才把文本写进结构化历史，屏幕上
//! 却是实时渲染的；因此观察屏幕散文区是 mux 会话获得打字机式流式输出的唯一
//! 来源。提取刻意保守：**宁可没有，也不给错**。

use crate::runtime::compact::truncate_runes;

/// 一次提取的结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProseTail {
    /// 当前轮次的散文正文（空表示没有可信内容）。
    pub text: String,
    /// 状态行文本（如 `Thinking · 1m 59s`）。
    pub status: String,
}

/// 去掉 ANSI 并把换行统一。
fn plain_lines(capture: &str) -> Vec<String> {
    let plain = crate::bridge::dialog::strip_ansi(capture);
    let plain = plain.replace("\r\n", "\n");
    plain.split('\n').map(str::to_owned).collect()
}

/// 把连续空白折叠成单个空格（基线 `collapseSpace`）。
pub fn collapse_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 装饰横线：至少 10 个 `─`。
pub fn is_rule_line(text: &str) -> bool {
    if text.chars().count() < 10 {
        return false;
    }
    text.chars().filter(|ch| *ch == '─').count() >= 10
}

/// 全是盲文点字（spinner 字形）。
pub fn is_spinner_glyph(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    text.chars()
        .all(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
}

/// 提取 Devin 终端快照里当前轮次的散文与状态行。
pub fn extract_devin_prose_tail(capture: &str) -> ProseTail {
    let lines = plain_lines(capture);

    // 1. 页脚边界：最后一个以 `❭` 开头的行是输入框占位符。
    let mut input_index: Option<usize> = None;
    for index in (0..lines.len()).rev() {
        if lines[index].trim().starts_with('❭') {
            input_index = Some(index);
            break;
        }
    }
    let Some(input_index) = input_index else {
        return ProseTail::default();
    };
    let mut footer_start = input_index;
    while footer_start > 0 {
        let trimmed = lines[footer_start - 1].trim();
        if is_rule_line(trimmed) || trimmed.is_empty() {
            footer_start -= 1;
            continue;
        }
        break;
    }

    // 2. 状态行：紧贴在页脚规则块之前。
    let mut status = String::new();
    if footer_start > 0 {
        for index in (0..footer_start).rev() {
            let trimmed = lines[index].trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains("Thinking")
                || trimmed.contains("esc twice")
                || trimmed.contains("Compacting")
                || trimmed.contains("interrupt")
            {
                status = collapse_space(trimmed);
            }
            break;
        }
    }

    let scroll = &lines[..footer_start];

    // 3. 轮次锚点：页脚之上最后一个提示回显。
    let mut anchor: Option<usize> = None;
    for index in (0..scroll.len()).rev() {
        if scroll[index].trim().starts_with('❭') {
            anchor = Some(index);
            break;
        }
    }
    let Some(anchor) = anchor else {
        // 看不到提示回显：轮次还没开始，或者回显已滚出快照。此时提取会有
        // 重放旧轮次的风险，保持安静。
        return ProseTail {
            text: String::new(),
            status,
        };
    };

    let start = anchor + 1;
    let mut end = scroll.len();
    while end > start {
        let trimmed = scroll[end - 1].trim();
        if trimmed.is_empty() || trimmed.contains("esc twice") || is_rule_line(trimmed) {
            end -= 1;
            continue;
        }
        break;
    }

    // 4. 收集散文行：跳过工具行（◆）、cwd 标记（●）、规则线与 spinner 行。
    let mut out: Vec<String> = Vec::new();
    for raw in &scroll[start..end] {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            if !out.is_empty() && out.last().is_some_and(|line| !line.is_empty()) {
                out.push(String::new());
            }
        } else if trimmed.starts_with('◆') || trimmed.starts_with('●') {
            // 工具行/目录标记结束当前段落，但轮次后面可能还有散文。
            if !out.is_empty() && out.last().is_some_and(|line| !line.is_empty()) {
                out.push(String::new());
            }
        } else if is_rule_line(trimmed) || trimmed.contains("esc twice") {
            // 界面装饰。
        } else if is_spinner_glyph(trimmed) {
            // 纯 spinner 行。
        } else {
            out.push(collapse_space(trimmed));
        }
    }
    while out.last().is_some_and(|line| line.is_empty()) {
        out.pop();
    }
    let mut text = out.join("\n").trim().to_owned();
    // 少于 4 个字符更像是渲染残留。
    if text.chars().count() < 4 {
        text.clear();
    }
    ProseTail { text, status }
}

/// 提取 Antigravity TUI 进行中的轻量状态标签（`Running command… 1s` 等）。
///
/// 空闲屏幕返回空串，避免已完成的轮次伪造出活动状态。
pub fn extract_antigravity_live_status(capture: &str) -> String {
    if capture.is_empty() {
        return String::new();
    }
    let lines = plain_lines(capture);

    // 先确认底部有「进行中」页脚。
    let mut footer_index: Option<usize> = None;
    let mut checked = 0;
    for index in (0..lines.len()).rev() {
        let trimmed = lines[index].trim();
        if trimmed.is_empty() {
            continue;
        }
        checked += 1;
        if checked > 6 {
            break;
        }
        let low = trimmed.to_lowercase();
        if (low.contains("esc to cancel") || low.contains("esc to interrupt"))
            && !low.contains("enter to select")
            && !low.contains("enter to confirm")
        {
            footer_index = Some(index);
            break;
        }
    }
    let Some(footer_index) = footer_index else {
        return String::new();
    };

    // 跳过页脚之上的输入框（`>`/`❯` 及其上方的规则线）。
    let mut scan_top = footer_index;
    let lower_bound = footer_index.saturating_sub(10);
    if footer_index > 0 {
        for index in (lower_bound..footer_index).rev() {
            let trimmed = lines[index].trim();
            if trimmed == ">"
                || trimmed.starts_with("> ")
                || trimmed == "❯"
                || trimmed.starts_with("❯ ")
            {
                scan_top = index;
                while scan_top > 0 {
                    let above = lines[scan_top - 1].trim();
                    if above.is_empty() || is_rule_line(above) {
                        scan_top -= 1;
                        continue;
                    }
                    break;
                }
                break;
            }
        }
    }

    let mut seen_non_empty = 0;
    if scan_top > 0 {
        for index in (0..scan_top).rev() {
            if seen_non_empty >= 8 {
                break;
            }
            let trimmed = lines[index].trim();
            if trimmed.is_empty() || is_rule_line(trimmed) || trimmed.starts_with('└') {
                continue;
            }
            seen_non_empty += 1;

            if trimmed
                .chars()
                .next()
                .is_some_and(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch))
            {
                let cleaned: String = trimmed
                    .trim_start_matches(|ch: char| {
                        ('\u{2800}'..='\u{28ff}').contains(&ch) || ch == ' ' || ch == '\t'
                    })
                    .to_owned();
                let cleaned = collapse_space(&cleaned);
                if !cleaned.is_empty() {
                    return truncate_runes(cleaned.trim(), 72);
                }
            }

            for prefix in ["● ", "○ "] {
                if let Some(body) = trimmed.strip_prefix(prefix) {
                    let body = collapse_space(body);
                    let low = body.to_lowercase();
                    if [
                        "thought",
                        "thinking",
                        "reading",
                        "resolving",
                        "writing",
                        "working",
                        "running",
                        "explored",
                        "used ",
                        "ran ",
                        "searching",
                        "editing",
                    ]
                    .iter()
                    .any(|candidate| low.starts_with(candidate))
                    {
                        return truncate_runes(body.trim(), 72);
                    }
                }
            }
        }
    }
    "工作中…".to_owned()
}
