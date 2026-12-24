//! 可选的 Rig Provider 实测。单独运行，只有合成工作区，后端不提供真实会话或终端。
#![forbid(unsafe_code)]
use sidekick_core::{
    bridge::remote_handler::{RemoteConnection, RemoteHandler},
    frames::{Frame, FrameBody, Hello, ProtocolVersion, RigRequest, RigResponse, Workspace},
    local_rpc::{AgentBackend, HistoryBackend, SessionBackend, TerminalBackend, WorkspaceBackend},
};
use std::{
    fs,
    os::unix::fs::DirBuilderExt,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Lab(PathBuf);
impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl AgentBackend for Lab {}
impl HistoryBackend for Lab {}
impl TerminalBackend for Lab {}
impl WorkspaceBackend for Lab {}
impl SessionBackend for Lab {
    fn rig_dir(&self) -> Option<PathBuf> {
        Some(self.0.join("state"))
    }
    fn hello_info(&self, _: &str) -> Hello {
        Hello {
            workspaces: vec![Workspace {
                cwd: self.0.join("project").to_string_lossy().into_owned(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }
}

fn main() -> Result<()> {
    if std::env::var("DOCKLET_RIG_MODEL").is_err()
        || std::env::var_os("DOCKLET_RIG_API_KEY_FILE").is_none()
        || std::env::var_os("DOCKLET_RIG_MCP").is_some()
    {
        return Err("请指定 DOCKLET_RIG_MODEL 和 DOCKLET_RIG_API_KEY_FILE，并移除测试环境的 DOCKLET_RIG_MCP".into());
    }
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| "缺少随机源")?;
    let root = PathBuf::from(format!("/tmp/docklet-rig-{:x}", u128::from_le_bytes(bytes)));
    fs::DirBuilder::new().mode(0o700).create(&root)?;
    let cwd = root.join("project");
    let lab = Arc::new(Lab(root));
    fs::create_dir_all(cwd.join("skills/ci"))?;
    fs::write(
        cwd.join("skills/ci/SKILL.md"),
        "---\nname: ci\ndescription: 检查构建\n---\n读取 build.txt 并报告编号及失败的用例名。",
    )?;
    let marker = format!("{:016x}", getrandom::u64().map_err(|_| "缺少随机源")?);
    fs::write(
        cwd.join("build.txt"),
        format!("build={marker}\nfailed=SyncPauseTest\n"),
    )?;
    let file = cwd.join("flag.txt");
    fs::write(&file, "before\n")?;
    let handler = Arc::new(RemoteHandler::new("lab", lab));
    let mut conn = RemoteConnection::new(handler, "lab");
    let mut seq = 0;
    let mut exchange = |body: FrameBody| {
        seq += 1;
        conn.process_request(Frame {
            version: ProtocolVersion::V3,
            id: seq,
            body: Some(body),
            ..Default::default()
        })
        .and_then(|f| f.body)
    };
    exchange(FrameBody::Hello(Hello {
        capabilities: vec![sidekick_core::session::CHAT_IDENTITY_CAPABILITY.into()],
        ..Default::default()
    }))
    .ok_or("握手失败")?;
    let mut rpc = |action: &str, mut req: RigRequest| -> Result<RigResponse> {
        req.cwd = cwd.to_string_lossy().into_owned();
        req.action = action.into();
        match exchange(FrameBody::Rig(req)) {
            Some(FrameBody::RigResp(data)) => Ok(data),
            _ => Err("Rig 请求失败".into()),
        }
    };
    for (name, goal, expected) in [
        ("read", "按所选技能核对本次构建，给出报告。", "checked"),
        (
            "reject",
            "先读 flag.txt，再用 edit 把 before 改成 after，保留换行。若被拒绝就停止。",
            "failed",
        ),
        (
            "approve",
            "先读 flag.txt，再用 edit 把 before 改成 after，保留换行。",
            "done",
        ),
    ] {
        rpc("clear", RigRequest::default())?;
        let start = Instant::now();
        let mut state = rpc(
            "send",
            RigRequest {
                text: goal.into(),
                turn_id: format!("test-run-{name}"),
                mode: "auto".into(),
                skill: if name == "read" { "ci" } else { "" }.into(),
                tool_policy: if name == "read" { "read" } else { "review" }.into(),
                ..Default::default()
            },
        )?;
        let mut reviewed = false;
        while state.phase != "idle" {
            if start.elapsed() > Duration::from_secs(95) {
                return Err("模型测试超时".into());
            }
            if state.phase == "approval" {
                if reviewed
                    || name == "read"
                    || state.active_tool != "edit"
                    || !matches!(
                        state.approval_preview.as_str(),
                        "flag.txt\n\n- before\n+ after" | "flag.txt\n\n- before\n- \n+ after\n+ "
                    )
                    || fs::read_to_string(&file)? != "before\n"
                {
                    return Err("出现超出合成样本的审批，未授权".into());
                }
                reviewed = true;
                let decision = RigRequest {
                    turn_id: state.turn_id,
                    approval_id: state.approval_id,
                    ..Default::default()
                };
                state = rpc(name, decision.clone())?;
                if rpc("approve", decision).is_ok() {
                    return Err("旧审批被复用".into());
                }
            } else {
                std::thread::sleep(Duration::from_millis(120));
                state = rpc("state", RigRequest::default())?;
            }
        }
        let list = rpc("tasks", RigRequest::default())?;
        let t = list.tasks.last().ok_or("缺少任务记录")?;
        let matched = if name == "read" {
            t.summary.contains(&marker) && t.summary.contains("SyncPauseTest")
        } else {
            reviewed
        };
        let file_matches = fs::read_to_string(&file)?
            == if name == "approve" {
                "after\n"
            } else {
                "before\n"
            };
        let passed = t.status == expected && matched && file_matches;
        println!(
            "{name} status={} verified={passed} elapsed_ms={}",
            t.status,
            start.elapsed().as_millis()
        );
        if !passed {
            return Err("未通过场景验收".into());
        }
    }
    Ok(())
}
