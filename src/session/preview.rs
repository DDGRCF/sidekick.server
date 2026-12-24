//! 面向会话列表的 Markdown 纯文本摘要。
use super::{Message, Part, Role};

/// 从助手消息提取单行纯文本预览（基线 MessageReplyPreview 语义，无正则实现）。
/// 非助手消息返回空串；max_runes<=0 按 180 计。
pub fn message_reply_preview(message: &Message, max_runes: usize) -> String {
    if message.role != Role::Assistant {
        return String::new();
    }
    let limit = if max_runes == 0 { 180 } else { max_runes };
    // 先处理可跨行、跨部件的链接。之后逐行折叠空白，最多保留 limit 个字符。
    let mut joined = String::new();
    for part in &message.parts {
        if let Part::Text(text) = part {
            for line in text.text.trim().lines() {
                let trimmed = line.trim_start();
                let fence = trimmed.starts_with("```")
                    && trimmed[3..]
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '+' | '-'));
                if !fence {
                    joined.push_str(line);
                }
                joined.push('\n');
            }
        }
    }
    let mut plain = replace_markdown_links(joined);
    plain.retain(|c| c != '`');
    let mut preview = String::new();
    let mut count = 0;
    for line in plain.lines() {
        let mut line = std::borrow::Cow::Borrowed(strip_line_prefixes(line));
        for marker in ["**", "__", "~~"] {
            if line.contains(marker) {
                line = std::borrow::Cow::Owned(line.replace(marker, ""));
            }
        }
        for word in line.split_whitespace() {
            let separator = (!preview.is_empty()).then_some(' ');
            for ch in separator.into_iter().chain(word.chars()) {
                if count == limit {
                    preview.pop();
                    preview.truncate(preview.trim_end().len());
                    preview.push('…');
                    return preview;
                }
                preview.push(ch);
                count += 1;
            }
        }
    }
    preview
}

fn replace_markdown_links(text: String) -> String {
    if !text.contains("](") {
        return text;
    }
    let mut out = String::new();
    let mut rest = text.as_str();
    // 只在 ASCII 分隔符处分片，避免整段 UTF-8 展开成字符数组。
    while let Some(start) = rest.find('[') {
        let Some((label, after)) = rest[start + 1..].split_once(']') else {
            break;
        };
        let Some(url) = after.strip_prefix('(') else {
            out.push_str(&rest[..rest.len() - after.len()]);
            rest = after;
            continue;
        };
        let Some((_, tail)) = url.split_once(')') else {
            break;
        };
        let prefix = &rest[..start];
        out.push_str(prefix.strip_suffix('!').unwrap_or(prefix));
        out.push_str(label);
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn strip_line_prefixes(line: &str) -> &str {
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
                return rest;
            }
        }
    }
    // quote: > 后可选一个空格
    if let Some(after) = rest.strip_prefix('>') {
        return after.strip_prefix(' ').unwrap_or(after);
    }
    // list: -/*/+ 或 数字. 后跟空白
    let bytes = rest.as_bytes();
    if !bytes.is_empty()
        && (bytes[0] == b'-' || bytes[0] == b'*' || bytes[0] == b'+')
        && bytes.len() > 1
        && (bytes[1] as char).is_whitespace()
    {
        return rest[1..].trim_start();
    }
    let digit_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digit_len > 0 && rest[digit_len..].starts_with(". ") {
        return &rest[digit_len + 2..];
    }
    rest
}
