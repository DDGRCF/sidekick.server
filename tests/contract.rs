//! 核对实验分支的帧清单，防止协议新增字段后遗漏验收项。
#![forbid(unsafe_code)]

const SCHEMA: &str = include_str!("../proto/sidekick/v1/remote.proto");
const MATRIX: &str = include_str!("../docs/frames.md");

#[test]
fn frame_matrix_tracks_every_v3_body() -> Result<(), &'static str> {
    let (_, frame) = SCHEMA.split_once("message Frame {").ok_or("缺少 Frame")?;
    let (_, body) = frame.split_once("oneof body {").ok_or("缺少 body")?;
    let (fields, _) = body.split_once('}').ok_or("body 未闭合")?;
    let mut count = 0;
    for line in fields.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.trim_end_matches(';').split_whitespace();
        let ty = parts.next().ok_or("缺少类型")?;
        let name = parts.next().ok_or("缺少字段名")?;
        assert_eq!(parts.next(), Some("="));
        let number = parts.next().ok_or("缺少字段号")?;
        let row = format!("| {number} | `{name}` | `{ty}` |");
        assert_eq!(MATRIX.matches(&row).count(), 1, "缺失或重复的行 {row}");
        count += 1;
    }
    assert_eq!(count, 61, "修改 V3 范围前必须复核基线");
    Ok(())
}
