//! 面向会话列表的 Markdown 纯文本摘要。
use super::{Message, Part, Role};

/// 从助手消息提取单行纯文本预览（基线 MessageReplyPreview 语义，无正则实现）。
/// 非助手消息返回空串；max_runes<=0 按 180 计。
pub fn message_reply_preview(message: &Message, max_runes: usize) -> String {
    if message.role != Role::Assistant {
        return String::new();
    }
    let limit = if max_runes == 0 { 180 } else { max_runes };
    let mut raw_parts: Vec<String> = Vec::new();
    for part in &message.parts {
        if let Part::Text(text) = part {
            let trimmed = text.text.trim();
            if !trimmed.is_empty() {
                raw_parts.push(trimmed.to_owned());
            }
        }
    }
    if raw_parts.is_empty() {
        return String::new();
    }
    let joined = raw_parts.join("\n");
    let without_fences = strip_code_fences(&joined);
    let without_links = replace_markdown_links(&without_fences);
    let without_inline = strip_inline_code(&without_links);
    let mut cleaned = String::new();
    for line in without_inline.lines() {
        cleaned.push_str(&strip_line_prefixes(line));
        cleaned.push('\n');
    }
    let emphasis_removed = cleaned
        .replace("**", "")
        .replace("__", "")
        .replace("~~", "");
    let collapsed = emphasis_removed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = collapsed.trim();
    if collapsed.is_empty() {
        return String::new();
    }
    let runes: Vec<char> = collapsed.chars().collect();
    if runes.len() <= limit {
        return collapsed.to_owned();
    }
    if limit <= 1 {
        return "…".to_owned();
    }
    let head: String = runes[..limit - 1].iter().collect();
    format!("{}…", head.trim_end())
}

fn strip_code_fences(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        let is_fence = trimmed.starts_with("```")
            && trimmed[3..]
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '+' || c == '-');
        if is_fence {
            out.push(' ');
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

fn replace_markdown_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '!' || chars[i] == '[' {
            let start = if chars[i] == '!' { i + 1 } else { i };
            let close = if start < chars.len() && chars[start] == '[' {
                (start + 1..chars.len()).find(|&j| chars[j] == ']')
            } else {
                None
            };
            let end = match close {
                Some(close_pos) if close_pos + 1 < chars.len() && chars[close_pos + 1] == '(' => {
                    (close_pos + 2..chars.len()).find(|&j| chars[j] == ')')
                }
                _ => None,
            };
            if let (Some(close_pos), Some(end_pos)) = (close, end) {
                for c in &chars[start + 1..close_pos] {
                    out.push(*c);
                }
                i = end_pos + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn strip_inline_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_code = false;
    for c in text.chars() {
        if c == '`' {
            in_code = !in_code;
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_line_prefixes(line: &str) -> String {
    let mut rest = line;
    // 至多 3 个前导空格后判断行首标记（基线正则语义近似）。
    let mut spaces = 0usize;
    for c in rest.chars() {
        if c == ' ' && spaces < 3 {
            spaces += 1;
        } else {
            break;
        }
    }
    if spaces > 0 {
        rest = &rest[spaces..];
    }
    // heading: #{1,6} 后跟空白
    if let Some(stripped) = rest.strip_prefix('#') {
        let hashes = 1 + stripped.chars().take_while(|c| *c == '#').count();
        if hashes <= 6 {
            let after = &rest[hashes..];
            if after.starts_with(|c: char| c.is_whitespace()) {
                rest = after.trim_start();
                return rest.to_owned();
            }
        }
    }
    // quote: > 后可选一个空格
    if let Some(after) = rest.strip_prefix('>') {
        let after = after.strip_prefix(' ').unwrap_or(after);
        return after.to_owned();
    }
    // list: -/*/+ 或 数字. 后跟空白
    let bytes = rest.as_bytes();
    if !bytes.is_empty()
        && (bytes[0] == b'-' || bytes[0] == b'*' || bytes[0] == b'+')
        && bytes.len() > 1
        && (bytes[1] as char).is_whitespace()
    {
        return rest[1..].trim_start().to_owned();
    }
    let digit_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digit_len > 0 && rest[digit_len..].starts_with(". ") {
        return rest[digit_len + 2..].to_owned();
    }
    rest.to_owned()
}
