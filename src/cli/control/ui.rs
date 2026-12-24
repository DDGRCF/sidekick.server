//! 在 CLI 进程中等待，避免占用 Bridge 的连接名额或让 Agent 逐次轮询。
use super::{Fields, LocalError, Result, client, emit, shape, wire_request};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

fn exchange(path: &Path, fields: &Fields) -> Result<Value> {
    let mut reader = client::connect(path, &wire_request("ui", fields))?;
    let mut frame =
        client::read_frame(&mut reader)?.ok_or_else(|| LocalError::unavailable("bridge closed"))?;
    if frame["ok"] == true {
        shape("ui", fields, &mut frame)?;
    }
    Ok(frame)
}

pub(super) fn wait(path: &Path, fields: &Fields, out: &mut impl Write) -> Result<bool> {
    if !matches!(
        fields["ui"]["op"].as_str(),
        Some("open" | "poll" | "update")
    ) {
        return Err(LocalError::invalid("--wait requires open, update or poll"));
    }
    let started = Instant::now();
    let mut frame = exchange(path, fields)?;
    let mut poll = fields.clone();
    while frame["ok"] == true && frame["ui"]["state"] == "pending" {
        if started.elapsed() > Duration::from_secs(901) {
            return Err(LocalError::unavailable("UI deadline exceeded"));
        }
        let ui = &frame["ui"];
        poll.insert(
            "ui".into(),
            json!({"op":"poll","ticket":ui["ticket"],"revision":ui["revision"]}),
        );
        std::thread::sleep(Duration::from_millis(600));
        frame = exchange(path, &poll)?;
    }
    let ok = frame["ok"] == true;
    if ok {
        let ui = &mut frame["ui"];
        poll.insert(
            "ui".into(),
            json!({"op":"close","ticket":ui["ticket"],"revision":ui["revision"]}),
        );
        if let Some(object) = ui.as_object_mut() {
            object.remove("ticket");
        }
    }
    emit(out, &frame)?;
    // Only retire a result after stdout accepted it. An interrupted client leaves a bounded lease.
    if ok {
        let _ = exchange(path, &poll);
    }
    Ok(ok)
}
