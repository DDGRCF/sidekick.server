//! Pi 把调用标记作为普通文本返回时，仅处理显示，绝不执行文本里的调用。

use crate::frames::Part;

const MARK: &str = "<｜DSML｜";
const NOTICE: &str = "模型返回了文本形式的工具调用，未执行。";
const NAMES: [&str; 3] = ["function_calls", "tool_calls", "calls"];

pub(crate) fn normalize(parts: &mut [Part]) {
    for part in parts {
        if let Part::Text(body) = part
            && let Some(display) = render(&body.text, false)
        {
            body.text = display;
        }
    }
}

// 仅匹配独占行起点的调用容器，避免改动解释性文字和 Markdown 代码块。
pub(crate) fn render(input: &str, streaming: bool) -> Option<String> {
    if !input.contains(MARK) && !input.contains("DSML｜ calls>") {
        return if streaming {
            strip_partial(input)
        } else {
            None
        };
    }
    let mut fenced = false;
    let mut offset = 0;
    for line in input.split_inclusive('\n') {
        let start = line.trim_start();
        if start.starts_with("```") || start.starts_with("~~~") {
            fenced = !fenced;
        }
        if !fenced
            && let Some(header) = start
                .strip_prefix(MARK)
                .or_else(|| start.strip_prefix("DSML｜"))
        {
            let header = header.trim_start();
            let prefix = &input[..offset];
            let Some(name) = NAMES.iter().find(|name| {
                header
                    .strip_prefix(**name)
                    .is_some_and(|s| s.starts_with('>'))
            }) else {
                if streaming
                    && offset + line.len() == input.len()
                    && NAMES.iter().any(|n| n.starts_with(header))
                {
                    return Some(prefix.to_owned());
                }
                offset += line.len();
                continue;
            };
            let rest = &input[offset..];
            let (_, body) = rest.split_once('>')?;
            let body = body.trim_start();
            if !body
                .strip_prefix(MARK)
                .is_some_and(|s| s.trim_start().starts_with("invoke "))
            {
                return (streaming && body.len() < 64).then(|| prefix.to_owned());
            }
            let mut out = format!("{prefix}{NOTICE}");
            let end = format!("</｜DSML｜{name}>");
            let spaced = format!("</｜DSML｜ {name}>");
            let (block, tail) = body
                .split_once(&end)
                .or_else(|| body.split_once(&spaced))
                .unwrap_or((body, ""));
            for (content, complete) in sources(block) {
                if !complete && !streaming {
                    out.push_str("\n\n源码不完整。");
                }
                let fence = "`".repeat(3.max(longest_backticks(content) + 1));
                let language = if content.trim_start().starts_with("<svg") {
                    "svg"
                } else {
                    ""
                };
                out.push_str(&format!("\n\n{fence}{language}\n{content}\n{fence}"));
            }
            out.push_str(tail);
            return Some(out);
        }
        offset += line.len();
    }
    None
}

fn strip_partial(input: &str) -> Option<String> {
    let last = input.rsplit('\n').next()?.trim_start();
    (!last.is_empty() && MARK.starts_with(last))
        .then(|| input[..input.len() - last.len()].to_owned())
}

fn longest_backticks(input: &str) -> usize {
    let mut run = 0;
    let mut longest = 0;
    for b in input.bytes() {
        if b == b'`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

// 输出期间提供尚未闭合的源码，避免长 SVG 再次等到整条提交才显示。
fn sources(block: &str) -> impl Iterator<Item = (&str, bool)> {
    block.split(MARK).skip(1).filter_map(|part| {
        let parameter = part.trim_start().strip_prefix("parameter ")?;
        let (attrs, value) = parameter.split_once('>')?;
        if !attrs.starts_with("name=\"content\"") && !attrs.starts_with("name\"content\"") {
            return None;
        }
        if let Some((s, _)) = value
            .split_once("</｜DSML｜parameter>")
            .or_else(|| value.split_once("</｜DSML｜ parameter>"))
        {
            return Some((s, true));
        }
        let body = value
            .rsplit_once('<')
            .filter(|(_, suffix)| {
                "/｜DSML｜parameter>".starts_with(suffix)
                    || "/｜DSML｜ parameter>".starts_with(suffix)
            })
            .map_or(value, |(prefix, _)| prefix);
        Some((body, false))
    })
}
