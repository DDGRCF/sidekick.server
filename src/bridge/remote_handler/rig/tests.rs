//! 通过隔离的假模型和内存会话核对委派、重连、转出与召回。
mod batches;
mod delivery;
pub(super) mod fixture;
mod sdk;
use super::*;
use crate::frames::{Frame, FrameBody, Hello, ProtocolVersion, Session, ToolInfo, Workspace};
use crate::frames::{
    GetMediaRequest, GetMediaResponse, MediaPart, Message, Part, Role, TextPart, ThinkingPart,
};
use crate::local_rpc::{
    AgentBackend, HistoryBackend, RpcSessionHandle, SessionBackend, SessionRpcHandle,
    TerminalBackend, WorkspaceBackend,
};
use crate::session::{SessionSpec, SingleSession};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Fake {
    root: PathBuf,
    session: Arc<SingleSession>,
    sends: AtomicUsize,
    offline: AtomicBool,
    discovery: AtomicBool,
}
impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
impl HistoryBackend for Fake {
    fn get_messages_page(
        &self,
        tool: &str,
        conv: &str,
        after: u64,
        before: u64,
        limit: u32,
    ) -> Result<(Vec<Message>, bool, u64), LocalError> {
        assert_eq!((tool, conv), ("pi", "conv-pi"));
        Ok(self.session.messages_page(after, before, limit))
    }
}
impl AgentBackend for Fake {}
impl TerminalBackend for Fake {}
impl WorkspaceBackend for Fake {
    fn get_media(&self, req: &GetMediaRequest) -> Result<GetMediaResponse, LocalError> {
        assert_eq!(req.media_id, "report-card");
        assert_eq!(req.limit, 4096);
        Ok(GetMediaResponse {
            media_id: req.media_id.clone(),
            data: b"report-evidence".to_vec(),
            total_size: 15,
            eof: true,
            ..Default::default()
        })
    }
}
impl SessionBackend for Fake {
    fn rig_models(&self) -> Option<Vec<crate::frames::ModelOption>> {
        if !self.discovery.load(Ordering::Relaxed) {
            return None;
        }
        if self.offline.load(Ordering::Relaxed) {
            return Some(Vec::new());
        }
        Some(
            ["one", "two"]
                .into_iter()
                .map(|name| crate::frames::ModelOption {
                    id: format!("pi:test/{name}"),
                    provider: "test".into(),
                    name: name.into(),
                    current: name == "one",
                    ..Default::default()
                })
                .collect(),
        )
    }
    fn rig_skill_home(&self) -> &str {
        self.root.to_str().unwrap_or_default()
    }
    fn rig_dir(&self) -> Option<PathBuf> {
        (!self.offline.load(Ordering::Relaxed)).then(|| self.root.clone())
    }
    fn hello_info(&self, _: &str) -> Hello {
        Hello {
            workspaces: vec![
                Workspace {
                    cwd: self.root.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                Workspace {
                    cwd: "test".into(),
                    ..Default::default()
                },
            ],
            tools: vec![ToolInfo {
                name: "pi".into(),
                installed: true,
                ..Default::default()
            }],
            ..Default::default()
        }
    }
    fn rpc_session(&self, id: &str) -> Option<Arc<dyn RpcSessionHandle>> {
        (id == "sid-pi").then(|| {
            Arc::new(SessionRpcHandle::new(self.session.clone())) as Arc<dyn RpcSessionHandle>
        })
    }
    fn start_session(
        &self,
        tool: &str,
        cwd: &str,
        resume: &str,
        instance: &str,
    ) -> Result<Session, LocalError> {
        assert_eq!((tool, cwd, resume), ("pi", "test", ""));
        assert!(!instance.is_empty());
        Ok(self.session.proto_session())
    }
    fn send_prompt_to(&self, id: &str, conv: &str, text: &str) -> Result<(), LocalError> {
        assert_eq!((id, conv), ("sid-pi", "conv-pi"));
        if text == "follow" || self.session.messages_page(0, 0, 1).2 > 0 {
            self.session.append_message(
                Role::Assistant,
                &format!("fresh-{}", self.sends.load(Ordering::Relaxed)),
                "",
                vec![Part::Text(TextPart {
                    text: "fresh reply".into(),
                })],
                3,
            );
        } else {
            assert_eq!(text, "inspect");
        }
        self.sends.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
fn until<F: FnMut() -> Result<RigResponse, LocalError>>(
    mut poll: F,
    cond: impl Fn(&RigResponse) -> bool,
) -> Result<RigResponse, LocalError> {
    let until = Instant::now() + Duration::from_secs(8);
    loop {
        let r = poll()?;
        if cond(&r) {
            return Ok(r);
        }
        if Instant::now() >= until {
            return Err(failed());
        }
        std::thread::yield_now();
    }
}
#[test]
fn promote_live_call_and_recall_after_reconnect() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let mut req = RigRequest {
        action: "send".into(),
        mode: "auto".into(),
        text: "synthetic".into(),
        tool_policy: "review".into(),
        turn_id: "test-turn".into(),
        ..Default::default()
    };
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.cwd = "test".into();
    let frame = Frame {
        version: ProtocolVersion::V3,
        id: 5,
        body: Some(FrameBody::Rig(req.clone())),
        ..Default::default()
    };
    assert_eq!(Frame::decode(&frame.encode())?, frame);
    manager.handle(&backend, req.clone())?;
    manager.handle(&backend, req.clone())?;
    let get = || {
        manager.handle(
            &backend,
            RigRequest {
                cwd: "test".into(),
                action: "state".into(),
                ..Default::default()
            },
        )
    };
    until(get, |d| !d.calls.is_empty())?;
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    req.action = "promote".into();
    req.session_id = "sid-pi".into();
    req.conversation_id = "wrong".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.conversation_id = "conv-pi".into();
    let promoted = manager.handle(&backend, req.clone())?;
    assert_eq!(promoted.calls[0].status, "independent");
    assert!(promoted.calls[0].preview.is_empty());
    manager.handle(&backend, req.clone())?;
    req.action = "interrupt".into();
    assert_eq!(manager.handle(&backend, req.clone()), Err(stale()));
    let d = until(get, |d| d.phase == "idle")?;
    assert_eq!(d.lines.last().map(|l| l.text.as_str()), Some("已独立"));
    assert!(!fake.session.is_closed());
    assert!(d.memories.is_empty());
    // 记忆提案与派工是独立的结束决策。确认单独一轮的明确偏好。
    req.action = "send".into();
    req.turn_id = "preference-turn".into();
    req.text = "synthetic-preference".into();
    manager.handle(&backend, req.clone())?;
    let d = until(get, |r| r.phase == "idle")?;
    assert!(
        d.lines
            .iter()
            .any(|l| l.role == "memory_candidate" && l.text == "synthetic-preference")
    );
    req.action = "suggest".into();
    assert_eq!(
        manager.handle(&backend, req.clone())?.suggestions,
        ["检查结果？"]
    );
    req.action = "remember".into();
    req.text = "synthetic-preference".into();
    let confirmed = manager.handle(&backend, req.clone())?;
    assert!(!confirmed.lines.iter().any(|l| l.role == "memory_candidate"));
    req.action = "state".into();
    let fresh = Manager::default();
    let recovered = fresh.handle(&backend, req.clone())?;
    assert_eq!(recovered.memories, ["synthetic-preference"]);
    assert!(recovered.lines.is_empty());
    let restored = fresh.room("test", &fake.root, backend.as_ref())?;
    assert_eq!(lock(&restored).state.transfers.0.len(), 1);
    req.action = "forget".into();
    assert!(fresh.handle(&backend, req.clone())?.memories.is_empty());

    // 即使模型无视独立回答模式并给出派工，Bridge 也不得启动新执行。
    req.action = "send".into();
    req.mode = "solo".into();
    req.turn_id = "solo-turn".into();
    req.text = "synthetic".into();
    manager.handle(&backend, req)?;
    let solo = until(get, |d| d.phase == "idle")?;
    assert_eq!(solo.notice, "inference_failed");
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    Ok(())
}

fn setup() -> std::io::Result<Arc<Fake>> {
    let root = std::env::temp_dir().join(format!(
        "rig-test-{}",
        crate::bridge::service::random_instance_hex()
    ));
    std::fs::create_dir(&root)?;
    Ok(Arc::new(Fake {
        root,
        session: Arc::new(SingleSession::new(
            SessionSpec {
                sid: "sid-pi".into(),
                conversation_id: "conv-pi".into(),
                tool: "pi".into(),
                cwd: "test".into(),
                ..Default::default()
            },
            1,
        )),
        sends: AtomicUsize::default(),
        offline: AtomicBool::default(),
        discovery: AtomicBool::default(),
    }))
}

#[test]
fn reads_scoped_artifacts_and_delegates_again() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let media = |name: &str, dir: &str| {
        Part::Media(MediaPart {
            filename: name.into(),
            path: format!("{dir}/{name}"),
            media_id: "report-card".into(),
            size_bytes: 15,
            ..Default::default()
        })
    };
    fake.session.seed_messages(
        vec![Message {
            role: Role::Assistant,
            parts: vec![
                Part::Text(TextPart {
                    text: "summary".into(),
                }),
                Part::Thinking(ThinkingPart {
                    text: "hidden-marker".into(),
                }),
                media("report.md", "test"),
                media("outside.md", "other"),
                media("credentials.json", "test"),
            ],
            ..Default::default()
        }],
        2,
    );
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let mut req = RigRequest {
        action: "send".into(),
        mode: "auto".into(),
        cwd: "test".into(),
        text: "synthetic-loop".into(),
        tool_policy: "review".into(),
        turn_id: "tool-loop".into(),
        ..Default::default()
    };
    manager.handle(&backend, req.clone())?;
    req.action = "state".into();
    let response = until(
        || manager.handle(&backend, req.clone()),
        |d| d.phase == "idle",
    )?;
    assert_eq!(response.notice, "");
    assert_eq!(
        response.lines.last().map(|m| m.text.as_str()),
        Some("已补查")
    );
    assert_eq!(fake.sends.load(Ordering::Relaxed), 2);
    let traces: Vec<_> = response
        .lines
        .iter()
        .filter(|m| m.role == "tool")
        .map(|m| m.text.as_str())
        .collect();
    assert_eq!(
        traces,
        ["list_agents", "read_conversation", "read_artifact"]
    );
    assert!(
        !response
            .lines
            .iter()
            .any(|l| l.text.contains("report-evidence"))
    );
    let worker = Worker {
        model_id: String::new(),
        room: manager.room("test", &fake.root, backend.as_ref())?,
        backend: backend.clone(),
        cwd: "test".into(),
    };
    let mut catalog = tools::Catalog::new(&lock(&worker.room));
    let epoch = lock(&worker.room).state.epoch;
    let query = tools::Query::ReadMessage {
        agent: 0,
        seq: 1,
        offset: 0,
    };
    assert!(catalog.query(&worker, epoch, &query).is_some());
    req.action = "promote".into();
    req.session_id = "sid-pi".into();
    req.conversation_id = "conv-pi".into();
    manager.handle(&backend, req)?;
    assert!(catalog.query(&worker, epoch, &query).is_none());
    Ok(())
}

#[test]
fn failed_inference_reports_only_the_category_to_the_phone()
-> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    for (status, notice) in [
        (401, "model_auth"),
        (403, "model_auth"),
        (408, "model_timeout"),
        (429, "model_rate_limit"),
        (503, "model_unavailable"),
        (400, "model_request"),
    ] {
        let mut req = RigRequest {
            action: "send".into(),
            mode: "auto".into(),
            tool_policy: "read".into(),
            cwd: fake.root.to_string_lossy().into_owned(),
            turn_id: format!("status-{status}"),
            text: format!("synthetic-status-{status}"),
            ..Default::default()
        };
        manager.handle(&backend, req.clone())?;
        req.action = "state".into();
        let result = until(
            || manager.handle(&backend, req.clone()),
            |r| r.phase == "idle",
        )?;
        assert_eq!(result.notice, notice, "HTTP {status}");
        assert!(
            !result
                .lines
                .iter()
                .any(|l| l.text.contains("synthetic-private-error") || l.role == "tool")
        );
    }
    Ok(())
}

#[test]
fn native_stream_reads_once_and_replays_one_result() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    std::fs::write(fake.root.join("sample.txt"), "local-evidence-71")?;
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let mut req = RigRequest {
        action: "send".into(),
        mode: "auto".into(),
        cwd: fake.root.to_string_lossy().into_owned(),
        text: "synthetic-loopback".into(),
        turn_id: "loopback-test".into(),
        ..Default::default()
    };
    for policy in ["", "unknown"] {
        req.tool_policy = policy.into();
        assert!(manager.handle(&backend, req.clone()).is_err());
    }
    req.tool_policy = "read".into();
    manager.handle(&backend, req.clone())?;
    req.action = "state".into();
    let state = until(
        || manager.handle(&backend, req.clone()),
        |r| r.phase == "idle",
    )?;
    assert_eq!(
        state
            .lines
            .iter()
            .filter(|line| line.role == "tool" && line.text == "read")
            .count(),
        1
    );
    assert_eq!(
        state.lines.last().ok_or("no reply")?.text,
        "checked locally"
    );
    assert!(
        !state
            .lines
            .iter()
            .any(|line| line.text.contains("local-evidence-71"))
    );
    assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn tool_budget_and_solo_are_enforced() -> Result<(), Box<dyn std::error::Error>> {
    for (mode, expected) in [("solo", 0), ("auto", batch::MAX_CALLS)] {
        let backend: Arc<dyn LocalBackend> = setup()?;
        let manager = Manager::default();
        let mut req = RigRequest {
            action: "send".into(),
            mode: mode.into(),
            cwd: "test".into(),
            text: "synthetic-spin".into(),
            tool_policy: "review".into(),
            turn_id: "spin-test".into(),
            ..Default::default()
        };
        manager.handle(&backend, req.clone())?;
        req.action = "state".into();
        let response = until(
            || manager.handle(&backend, req.clone()),
            |d| d.phase == "idle",
        )?;
        assert_eq!(response.notice, "inference_failed");
        let calls = response.lines.iter().filter(|l| l.role == "tool").count();
        assert_eq!(calls, expected);
        assert!(response.calls.is_empty());
    }
    Ok(())
}

#[test]
fn scoped_edits_and_reads() -> Result<(), Box<dyn std::error::Error>> {
    use std::fs;
    let fake = setup()?;
    let root = fake.root.to_str().ok_or("invalid root")?;
    fs::write(fake.root.join("a.md"), "abc abc")?;
    assert!(workspace::Change::prepare(root, "a.md", Some("abc"), "ok").is_err());
    let edit = workspace::Change::prepare(root, "a.md", Some("abc abc"), "ok")?;
    fs::write(fake.root.join("a.md"), "newer")?;
    assert!(edit.apply(root).is_err());
    assert_eq!(workspace::read(root, "a.md", 0)?["text"], "newer");
    workspace::Change::prepare(root, "a.md", Some("wer"), "w")?.apply(root)?;
    assert_eq!(
        workspace::browse(root, "", Some("new"), true)?["matches"][0]["line"],
        1
    );
    std::os::unix::fs::symlink(&fake.root, fake.root.join("alias"))?;
    for path in [
        "alias/a.md",
        "../a.md",
        "/a.md",
        ".env",
        "auth.json",
        "a/../../b",
    ] {
        assert!(workspace::read(root, path, 0).is_err());
        assert!(workspace::Change::prepare(root, path, None, "x").is_err());
    }
    fs::hard_link(fake.root.join("a.md"), fake.root.join("link"))?;
    assert!(workspace::read(root, "link", 0).is_err());
    Ok(())
}

#[test]
fn losing_model_access_does_not_lock_an_active_approval() -> Result<(), Box<dyn std::error::Error>>
{
    for action in ["stop", "reject"] {
        let fake = setup()?;
        let backend: Arc<dyn LocalBackend> = fake.clone();
        let manager = Manager::default();
        let mut req = RigRequest {
            cwd: fake.root.to_string_lossy().into_owned(),
            action: "send".into(),
            turn_id: "offline-control".into(),
            mode: "auto".into(),
            tool_policy: "review".into(),
            text: "synthetic-write".into(),
            ..Default::default()
        };
        manager.handle(&backend, req.clone())?;
        req.action = "state".into();
        let waiting = until(
            || manager.handle(&backend, req.clone()),
            |r| r.phase == "approval",
        )?;
        fake.offline.store(true, Ordering::Relaxed);
        let current = manager.handle(&backend, req.clone())?;
        assert_eq!(current.approval_id, waiting.approval_id);
        req.approval_id = current.approval_id;
        req.action = "approve".into();
        assert!(manager.handle(&backend, req.clone()).is_err());
        req.action = action.into();
        manager.handle(&backend, req.clone())?;
        req.action = "state".into();
        until(
            || manager.handle(&backend, req.clone()),
            |r| r.phase == "idle",
        )?;
        assert!(!fake.root.join("note.md").exists());
        req.action = "send".into();
        req.turn_id = "next-offline".into();
        assert!(manager.handle(&backend, req).is_err());
    }
    Ok(())
}

#[test]
fn phone_gate_and_policy() -> Result<(), Box<dyn std::error::Error>> {
    for (policy, action, tool) in [
        ("read", "", "write"),
        ("edit", "", "write"),
        ("review", "approve", "write"),
        ("review", "reject", "write"),
        ("review", "stop", "write"),
        ("edit", "approve", "command"),
        ("edit", "reject", "command"),
    ] {
        let fake = setup()?;
        let backend: Arc<dyn LocalBackend> = fake.clone();
        let manager = Manager::default();
        let mut req = RigRequest {
            cwd: fake.root.to_string_lossy().into_owned(),
            action: "send".into(),
            turn_id: "phone-test".into(),
            mode: "auto".into(),
            text: format!("synthetic-{tool}"),
            tool_policy: policy.into(),
            ..Default::default()
        };
        manager.handle(&backend, req.clone())?;
        req.action = "state".into();
        let state = req.clone();
        let poll = || manager.handle(&backend, state.clone());
        let file = fake.root.join("note.md");
        if !action.is_empty() {
            let waiting = until(poll, |d| d.phase == "approval")?;
            assert!(!file.exists());
            assert!(!waiting.approval_id.is_empty());
            let mut cursor = 0;
            let alert = manager.feed.next(&mut cursor).ok_or("missing approval")?;
            assert_eq!(alert.kind, "approval");
            assert_eq!(alert.key, waiting.current_key);
            assert_ne!(alert.event_id, waiting.approval_id);
            assert!(manager.feed.next(&mut cursor).is_none());
            assert!(waiting.approval_preview.contains("synthetic"));
            req.action = "approve".into();
            assert!(manager.handle(&backend, req.clone()).is_err());
            req.approval_id = waiting.approval_id;
            req.turn_id = "wrong-turn".into();
            assert!(manager.handle(&backend, req.clone()).is_err());
            req.turn_id = state.turn_id.clone();
            req.action = action.into();
            assert!(
                manager
                    .handle(&backend, req.clone())?
                    .approval_preview
                    .is_empty()
            );
            assert!(manager.handle(&backend, req.clone()).is_err());
        }
        let result = until(poll, |d| d.phase == "idle")?;
        let success = action == "approve" || (action.is_empty() && policy == "edit");
        assert_eq!(file.exists(), success && tool == "write");
        let tasks = manager.handle(
            &backend,
            RigRequest {
                cwd: state.cwd.clone(),
                action: "tasks".into(),
                ..Default::default()
            },
        )?;
        let expected = if action == "stop" {
            "stopped"
        } else if success {
            "done"
        } else {
            "failed"
        };
        assert_eq!(
            tasks.tasks[0].status, expected,
            "a denied operation must not report success"
        );
        if action == "stop" {
            assert_eq!(result.notice, "stopped");
        } else {
            assert_eq!(
                result.lines.last().ok_or("missing reply")?.text,
                if success { "complete" } else { "declined" }
            );
        }
    }
    Ok(())
}

#[test]
fn project_skill_is_scoped_to_one_auto_turn() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let dir = fake.root.join("skills");
    std::fs::create_dir_all(dir.join("example"))?;
    std::fs::create_dir_all(dir.join("missing"))?;
    std::fs::create_dir_all(dir.join("linked"))?;
    std::fs::create_dir_all(dir.join("invalid"))?;
    std::fs::write(dir.join("invalid/SKILL.md"), [0xff])?;
    let path = dir.join("example/SKILL.md");
    std::fs::write(
        &path,
        "---\nname: example\ndescription: '核对示例'\n---\nskill-body-marker",
    )?;
    std::os::unix::fs::symlink(&path, dir.join("linked/SKILL.md"))?;
    std::os::unix::fs::symlink(dir.join("example"), dir.join("alias"))?;
    let cwd = fake.root.to_string_lossy().into_owned();
    let backend: Arc<dyn LocalBackend> = fake;
    let manager = Manager::default();
    let state = || {
        manager.handle(
            &backend,
            RigRequest {
                cwd: cwd.clone(),
                action: "state".into(),
                ..Default::default()
            },
        )
    };
    let idle = state()?;
    assert_eq!(idle.skills.len(), 1);
    assert_eq!(idle.skills[0].name, "example");
    assert_eq!(idle.skills[0].description, "核对示例");
    let mut req = RigRequest {
        cwd: cwd.clone(),
        action: "send".into(),
        mode: "auto".into(),
        tool_policy: "read".into(),
        turn_id: "skill-123".into(),
        text: "synthetic-skill".into(),
        ..Default::default()
    };
    for bad in ["../example", "alias", "linked", "missing", "invalid"] {
        req.skill = bad.into();
        assert!(manager.handle(&backend, req.clone()).is_err());
    }
    req.skill = "example".into();
    req.mode = "solo".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.mode = "auto".into();
    req.tool_policy.clear();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.tool_policy = "read".into();
    assert!(state()?.lines.is_empty());
    manager.handle(&backend, req.clone())?;
    let result = until(state, |d| d.phase == "idle")?;
    assert_eq!(result.lines.last().ok_or("no reply")?.text, "skill applied");
    assert_eq!(
        result
            .lines
            .iter()
            .filter(|l| l.role == "tool" && l.text == "read_skill")
            .count(),
        1
    );
    assert!(
        !result
            .lines
            .iter()
            .any(|l| l.text.contains("skill-body-marker"))
    );
    std::fs::remove_file(path)?;
    manager.handle(&backend, req.clone())?;
    req.turn_id = "skill-456".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.skill.clear();
    manager.handle(&backend, req)?;
    let next = until(state, |d| d.phase == "idle")?;
    assert!(next.skills.is_empty());
    assert_eq!(next.lines.last().ok_or("no reply")?.text, "no skill");
    Ok(())
}

#[test]
fn auto_skills_load_pages_only_on_demand() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let dir = fake.root.join(".agents/skills/sample");
    std::fs::create_dir_all(&dir)?;
    let mut doc = String::from("---\ndescription: sample description\n---\n");
    doc.push_str(&"x".repeat(8192 - doc.len()));
    doc.push_str("second-page");
    std::fs::write(dir.join("SKILL.md"), doc)?;
    let cwd = fake.root.to_string_lossy().into_owned();
    let backend: Arc<dyn LocalBackend> = fake;
    let manager = Manager::new(backend.as_ref());
    assert!(std::path::Path::new(&cwd).join(".rig/skills").is_dir());
    let state = || {
        manager.handle(
            &backend,
            RigRequest {
                cwd: cwd.clone(),
                action: "state".into(),
                ..Default::default()
            },
        )
    };
    let listed = state()?.skills;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "sample");
    assert_eq!(listed[0].description, "sample description");
    for (mode, expected) in [("solo", "no index"), ("auto", "loaded both pages")] {
        manager.handle(
            &backend,
            RigRequest {
                cwd: cwd.clone(),
                action: "send".into(),
                mode: mode.into(),
                tool_policy: "read".into(),
                turn_id: format!("discovery-{mode}"),
                text: "synthetic-discovery".into(),
                ..Default::default()
            },
        )?;
        let result = until(state, |d| d.phase == "idle")?;
        assert_eq!(result.lines.last().ok_or("no reply")?.text, expected);
        let trace: Vec<_> = result
            .lines
            .iter()
            .filter(|l| l.role == "tool")
            .map(|l| l.text.as_str())
            .collect();
        if mode == "solo" {
            assert!(trace.is_empty());
        } else {
            assert_eq!(trace, ["list_skills", "read_skill", "read_skill"]);
        }
    }
    Ok(())
}

#[test]
fn parallel_reads_keep_order_and_never_mutate() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let cwd = fake.root.to_string_lossy().into_owned();
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let room = manager.room(&cwd, &fake.root, backend.as_ref())?;
    std::fs::create_dir_all(fake.root.join("skills/example"))?;
    std::fs::write(fake.root.join("skills/example/SKILL.md"), "synthetic skill")?;
    let worker = Worker {
        model_id: String::new(),
        cwd,
        backend,
        room,
    };
    let mut catalog = tools::Catalog::new(&lock(&worker.room));
    let query = tools::Query::Parallel {
        calls: vec![
            tools::Query::Find {
                query: "SKILL".into(),
                path: String::new(),
            },
            tools::Query::ReadSkill {
                skill: "example".into(),
                offset: 0,
            },
            tools::Query::Write {
                path: "blocked".into(),
                content: "no".into(),
            },
        ],
    };
    let output = worker.step(&mut catalog, 0, &query, "edit", "test")?;
    assert_eq!(output[0]["matches"][0]["path"], "skills/example/SKILL.md");
    assert_eq!(output[1]["text"], "synthetic skill");
    assert!(output[2]["error"].is_string());
    assert!(!fake.root.join("blocked").exists());
    Ok(())
}

#[test]
fn guidance_replaces_inflight_plan() -> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let manager = Manager::default();
    let mut req = RigRequest {
        cwd: "test".into(),
        turn_id: "guide-123".into(),
        mode: "auto".into(),
        tool_policy: "read".into(),
        action: "send".into(),
        text: "synthetic-spin".into(),
        ..Default::default()
    };
    manager.handle(&backend, req.clone())?;
    req.action = "state".into();
    until(
        || manager.handle(&backend, req.clone()),
        |s| s.lines.iter().any(|l| l.role == "tool"),
    )?;
    req.text = "synthetic-guidance".into();
    req.action = "steer".into();
    manager.handle(&backend, req.clone())?;
    req.action = "state".into();
    let state = until(
        || manager.handle(&backend, req.clone()),
        |s| s.phase == "idle",
    )?;
    assert_eq!(
        state.lines.last().ok_or("missing reply")?.text,
        "redirected"
    );
    Ok(())
}

#[test]
fn follow_up_requires_live_approval_and_new_evidence() -> Result<(), Box<dyn std::error::Error>> {
    for transfer in [true, false] {
        let fake = setup()?;
        fake.session.seed_messages(
            vec![Message {
                role: Role::Assistant,
                parts: vec![Part::Text(TextPart {
                    text: "previous".into(),
                })],
                ..Default::default()
            }],
            2,
        );
        let backend: Arc<dyn LocalBackend> = fake.clone();
        let manager = Manager::default();
        let room = manager.room("test", &fake.root, backend.as_ref())?;
        {
            let mut r = lock(&room);
            r.data.turn_id = "follow-test".into();
            r.data.phase = "thinking".into();
            r.state.calls.push(RigCall {
                turn_id: "previous-turn".into(),
                session_id: "sid-pi".into(),
                conversation_id: "conv-pi".into(),
                status: "done".into(),
                tool: "pi".into(),
                ..Default::default()
            });
        }
        let worker = Worker {
            model_id: String::new(),
            cwd: "test".into(),
            backend: backend.clone(),
            room,
        };
        let mut catalog = tools::Catalog::new(&lock(&worker.room));
        let job = std::thread::spawn(move || {
            worker.step(
                &mut catalog,
                0,
                &tools::Query::SendAgent {
                    agent: 0,
                    text: "follow".into(),
                },
                "review",
                "test",
            )
        });
        let mut req = RigRequest {
            cwd: "test".into(),
            action: "state".into(),
            ..Default::default()
        };
        let state = until(
            || manager.handle(&backend, req.clone()),
            |d| d.phase == "approval",
        )?;
        if transfer {
            manager.handle(
                &backend,
                RigRequest {
                    cwd: "test".into(),
                    action: "promote".into(),
                    turn_id: "previous-turn".into(),
                    session_id: "sid-pi".into(),
                    conversation_id: "conv-pi".into(),
                    ..Default::default()
                },
            )?;
        }
        req.action = "approve".into();
        req.turn_id = state.turn_id;
        req.approval_id = state.approval_id;
        assert_eq!(manager.handle(&backend, req).is_err(), transfer);
        let result = job.join().map_err(|_| "worker failed")?;
        if transfer {
            assert!(result.is_err());
            assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
        } else {
            assert_eq!(result?["reply"], "fresh reply");
            assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
        }
    }
    Ok(())
}

#[test]
fn compacted_dialogue_and_tool_pairs_preserve_control_state()
-> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let dir = backend.rig_dir().ok_or("no config")?;
    let manager = Manager::default();
    let room = manager.room("test", &dir, backend.as_ref())?;
    let worker = Worker {
        model_id: String::new(),
        backend,
        room: room.clone(),
        cwd: "test".into(),
    };
    let input = {
        let mut r = lock(&room);
        r.context.window = 8192;
        r.context.summary = "prior-note".into();
        r.state.record(RigCall {
            turn_id: "0".into(),
            status: "done".into(),
            tool: "pi".into(),
            ..Default::default()
        });
        for i in 0..18 {
            r.data.turn_id = i.to_string();
            r.line("user", format!("goal-{i} {}", "evidence".repeat(140)));
            r.line("assistant", "accepted".into());
        }
        r.data.turn_id = "last".into();
        r.line("user", "latest".into());
        r.input("plan", false, "")
    };
    let mut obs = context::Observations::default();
    use rig_core::message::{ToolCall, ToolFunction, ToolName};
    for i in 0..4 {
        obs.record(vec![crate::bridge::rig_provider::Receipt {
            call: ToolCall::from_wire(
                i.to_string(),
                ToolFunction::new(ToolName::new("read")?, json!({"path":i})),
            ),
            result: json!({"text":"x".repeat(7900)}),
            error: false,
        }]);
    }
    let mut prompt = native::prepare(input).ok_or("missing prompt")?;
    assert!(worker.prepare_context(0, 0, &mut prompt, &mut obs));
    let input = prompt.input;
    assert_eq!(input["summary"], "## Goal\nupdated note");
    assert_eq!(input["tool_summary"], "## Goal\nsynthetic summary");
    assert!(!prompt.history.is_empty() && prompt.history.len() < 8);
    let rig_core::message::Message::Assistant(msg) =
        prompt.history[prompt.history.len() - 2].as_ref()
    else {
        return Err("lost tool batch".into());
    };
    assert_eq!(msg.tool_calls().next().ok_or("lost latest")?.id.wire(), "3");
    assert!(input["dialogue"].to_string().contains("latest"));
    assert!(!input["dialogue"].to_string().contains("goal-0"));
    assert_eq!(lock(&room).snapshot().calls.len(), 1);
    assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
    let input = {
        let mut r = lock(&room);
        r.context.summary = "bad-summary".into();
        for i in 20..38 {
            r.data.turn_id = i.to_string();
            r.line("user", format!("goal-{i} {}", "evidence".repeat(140)));
        }
        r.input("plan", false, "")
    };
    let mut prompt = native::prepare(input).ok_or("missing prompt")?;
    assert!(worker.prepare_context(0, 0, &mut prompt, &mut context::Observations::default()));
    let input = prompt.input;
    assert!(
        input["summary"]
            .as_str()
            .is_some_and(|s| s.starts_with("Partial history: "))
    );
    assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
    Ok(())
}

#[test]
fn legacy_memory_reflection_and_offline_mode() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let dir = backend.rig_dir().ok_or("no config")?;
    let path = memory::path(&dir, "test");
    std::fs::write(
        &path,
        br#"{"facts":["Rust preference"],"transfers":["old"]}"#,
    )?;
    let manager = Manager::default();
    let room = manager.room("test", &dir, backend.as_ref())?;
    let worker = Worker {
        model_id: String::new(),
        backend: backend.clone(),
        room: room.clone(),
        cwd: "test".into(),
    };
    let result = worker.reflect_memory("Rust", 0, Default::default(), false)?;
    assert_eq!(result["reflection"], "grounded in synthetic evidence");
    assert_eq!(result["evidence"][0]["text"], "Rust preference");
    assert_eq!(lock(&room).bank.facts().len(), 1);
    let mut req = RigRequest {
        cwd: "test".into(),
        action: "remember".into(),
        text: "Rust builds".into(),
        ..Default::default()
    };
    lock(&room).pending.add_experience(req.text.clone());
    manager.handle(&backend, req.clone())?;
    let loaded = Bank::load(&path)?;
    assert_eq!(loaded.transfers(), ["old"]);
    assert_eq!(
        loaded.query(&hindsight::Recall::new("Rust builds"))?[0]["kind"],
        "experience"
    );
    req.action = "forget".into();
    manager.handle(&backend, req.clone())?;
    // BGE 仍可能命中另一条未遗忘的 Rust 事实。核对原文和编号，删除最后一条后必须为空。
    let after = worker.reflect_memory("builds", 2, Default::default(), false)?;
    let rows = after["evidence"].as_array().ok_or("missing evidence")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "Rust preference");
    assert_eq!(rows[0]["id"], result["evidence"][0]["id"]);
    assert_eq!(Bank::load(&path)?.facts(), ["Rust preference"]);
    req.text = "Rust preference".into();
    manager.handle(&backend, req.clone())?;
    assert_eq!(
        worker.reflect_memory("builds", 3, Default::default(), false)?["evidence"],
        json!([])
    );
    std::fs::write(&path, "corrupt")?;
    let fresh = Manager::default();
    req.action = "state".into();
    assert!(fresh.handle(&backend, req.clone())?.memories.is_empty());
    req.action = "remember".into();
    assert!(fresh.handle(&backend, req).is_err());
    let offline = fresh.room("test", &dir, backend.as_ref())?;
    lock(&offline).state.record(RigCall {
        tool: "pi".into(),
        session_id: "sid-pi".into(),
        conversation_id: "conv-pi".into(),
        turn_id: "demo-turn".into(),
        status: "working".into(),
        ..Default::default()
    });
    let promote = RigRequest {
        action: "promote".into(),
        cwd: "test".into(),
        session_id: "sid-pi".into(),
        conversation_id: "conv-pi".into(),
        turn_id: "demo-turn".into(),
        ..Default::default()
    };
    assert_eq!(
        fresh.handle(&backend, promote)?.calls[0].status,
        "independent"
    );
    assert_eq!(agent_state::Transfers::load(&path, &[])?.0.len(), 1);
    assert_eq!(std::fs::read_to_string(path)?, "corrupt");
    Ok(())
}

#[test]
fn semantic_recall_survives_reload_and_forget() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let path = memory::path(&fake.root, "test");
    let mut bank = Bank::default();
    bank.edit("remember", "汽车", false)?;
    bank.save(&path)?;
    let mut bank = Bank::load(&path)?;
    let found = bank.query(&hindsight::Recall::new("car"))?;
    assert_eq!(found[0]["text"], "汽车");
    assert_eq!(found[0]["lexical"], false);
    assert_eq!(
        found[0]["id"],
        Bank::load(&path)?.query(&hindsight::Recall::new("汽车"))?[0]["id"]
    );
    assert!(found[0]["cosine"].is_number());
    assert!(
        Bank::load(&memory::path(&fake.root, "other"))?
            .recall("车辆")
            .is_empty()
    );
    bank.edit("forget", "汽车", false)?;
    bank.save(&path)?;
    assert!(bank.recall("轿车").is_empty());
    assert!(Bank::load(&path)?.recall("car").is_empty());
    Ok(())
}

#[test]
fn recall_tool_matches_documented_io() -> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let dir = backend.rig_dir().ok_or("no config")?;
    let manager = Manager::default();
    let room = manager.room("test", &dir, backend.as_ref())?;
    let worker = Worker {
        model_id: String::new(),
        backend,
        room: room.clone(),
        cwd: "test".into(),
    };
    let mut catalog = tools::Catalog::new(&lock(&room));
    let mut run =
        |request: serde_json::Value| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let epoch = lock(&room).state.epoch;
            Ok(worker.step(
                &mut catalog,
                epoch,
                &serde_json::from_value(request)?,
                "read",
                "test",
            )?)
        };
    for (text, experience) in [
        ("2025-03-10 Orion uses Atlas", false),
        ("2025-03-11 Orion tested Cedar", true),
        ("2025-03-12 Orion uses Cygnus", false),
    ] {
        if experience {
            lock(&room).pending.add_experience(text.into());
        }
        manager.handle(
            &worker.backend,
            RigRequest {
                cwd: "test".into(),
                action: "remember".into(),
                text: text.into(),
                ..Default::default()
            },
        )?;
    }
    let input = json!({"name":"recall_memory","query":"Orion"});
    let result = run(input.clone())?;
    let rows = result["results"]
        .as_array()
        .ok_or("missing results envelope")?;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["text"], "2025-03-12 Orion uses Cygnus");
    assert_eq!(rows[0]["type"], "world");
    assert_eq!(rows[0]["occurred_start"], "2025-03-12T00:00:00Z");
    assert!(
        rows[0]["mentioned_at"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );
    assert!(
        rows[0]["entities"]
            .as_array()
            .is_some_and(|v| v.contains(&json!("cygnus")))
    );
    assert!(rows[0]["id"].as_str().is_some_and(|v| !v.is_empty()));
    let limited = run(json!({"name":"recall_memory","query":"Orion","max_tokens":1}))?;
    assert_eq!(limited["results"], json!([rows[0]]));
    for req in [
        json!({"query":"Orion","max_tokens":0}),
        json!({"query":"..."}),
        json!({"query":"Orion","types":["observation"]}),
    ] {
        let mut req = req;
        req["name"] = json!("recall_memory");
        assert_eq!(run(req)?["results"], json!([]));
    }
    let filtered = run(json!({"name":"recall_memory","query":"Orion","types":["experience"]}))?;
    assert_eq!(filtered["results"].as_array().map(Vec::len), Some(1));
    assert_eq!(filtered["results"][0]["type"], "experience");
    let shifted = run(
        json!({"name":"recall_memory","query":"Orion","temporal_window":{"start":"2025-03-10T00:00:00Z","end":"2025-03-10T00:00:00Z"}}),
    )?;
    assert!(rows.iter().all(|row| row["cosine"].is_number()));
    assert_eq!(shifted["results"][0]["text"], "2025-03-10 Orion uses Atlas");
    assert_eq!(shifted["results"].as_array().map(Vec::len), Some(3));
    let strict =
        run(json!({"name":"recall_memory","query":"Orion","since":1741564800,"until":1741651200}))?;
    assert_eq!(strict["results"][0]["text"], "2025-03-10 Orion uses Atlas");
    assert_eq!(strict["results"].as_array().map(Vec::len), Some(1));
    let relative = run(
        json!({"name":"recall_memory","query":"昨天","query_timestamp":"2025-03-12T08:00:00+08:00"}),
    )?;
    // 同一事实可由不同检索路径命中。编号、类型和日期稳定，词法命中取决于查询。
    assert_eq!(relative["results"].as_array().map(Vec::len), Some(1));
    for key in [
        "id",
        "text",
        "type",
        "occurred_start",
        "mentioned_at",
        "entities",
    ] {
        assert_eq!(relative["results"][0][key], filtered["results"][0][key]);
    }
    assert_eq!(relative["results"][0]["lexical"], false);
    assert_eq!(filtered["results"][0]["lexical"], true);
    for invalid in [
        json!({"query":" "}),
        json!({"query":"Orion","query_timestamp":"2025-02-29"}),
        json!({"query":"Orion","types":["bad"]}),
        json!({"query":"Orion","since":2,"until":1}),
    ] {
        let mut req = invalid;
        req["name"] = json!("recall_memory");
        assert!(run(req).is_err());
    }
    let reflection = run(json!({"name":"reflect_memory","query":"Orion","include_facts":true}))?;
    assert_eq!(reflection["based_on"]["memories"], json!([rows[0]]));
    assert_eq!(reflection["text"], "grounded in synthetic evidence");
    assert_eq!(reflection["evidence"], result["results"]);
    let follow = run(
        json!({"name":"reflect_memory","query":"Orion synthetic-recheck","include_facts":true}),
    )?;
    assert_eq!(follow["text"], "checked via memory loop");
    let missing = run(json!({"name":"reflect_memory","query":"🌑","include_facts":true}))?;
    assert_eq!(missing["text"], "");
    assert_eq!(missing["based_on"]["memories"], json!([]));
    manager.handle(
        &worker.backend,
        RigRequest {
            cwd: "test".into(),
            action: "forget".into(),
            text: "2025-03-12 Orion uses Cygnus".into(),
            ..Default::default()
        },
    )?;
    let after = run(input)?;
    let remaining = after["results"]
        .as_array()
        .ok_or("missing results after forget")?;
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().all(|row| row["id"] != rows[0]["id"]));
    Ok(())
}

#[test]
fn retention_review_and_forgetting_survive_reconnect() -> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let dir = backend.rig_dir().ok_or("no config")?;
    let manager = Manager::default();
    let act = |action: &str, text: &str| {
        manager.handle(
            &backend,
            RigRequest {
                action: action.into(),
                text: text.into(),
                tool_policy: "review".into(),
                turn_id: "retain-01".into(),
                cwd: "test".into(),
                mode: "auto".into(),
                ..Default::default()
            },
        )
    };
    act("remember", "Orion uses Atlas")?;
    act("remember", "Atlas provides CI")?;
    act("send", "synthetic-retain Orion Atlas prefer Rust")?;
    let state = until(|| act("state", ""), |r| r.phase == "idle")?;
    assert_eq!(state.memories, ["Orion uses Atlas", "Atlas provides CI"]);
    assert_eq!(
        state
            .lines
            .iter()
            .filter(|l| l.role == "memory_candidate")
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>(),
        ["prefer Rust", "Orion uses Atlas CI"]
    );
    let file = memory::path(&dir, "test");
    let obs = hindsight::Recall::observations("Orion");
    assert!(Bank::load(&file)?.query(&obs)?.is_empty());
    act("remember", "Orion uses Atlas CI")?;
    let stored = Bank::load(&file)?;
    let rows = stored.query(&obs)?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "Orion uses Atlas CI");
    assert_eq!(rows[0]["proof_count"], 2);
    assert_eq!(stored.memory().source_id("Orion uses Atlas CI"), None);
    act("remember", "prefer Rust")?;
    assert_eq!(
        act("forget", "Atlas provides CI")?.memories,
        ["Orion uses Atlas", "prefer Rust"]
    );
    assert!(Bank::load(&file)?.query(&obs)?.is_empty());
    Ok(())
}

#[test]
fn proposed_memories_are_bound_to_visible_sources_and_turn()
-> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let dir = backend.rig_dir().ok_or("no config")?;
    let manager = Manager::default();
    let room = manager.room("test", &dir, backend.as_ref())?;
    let mut r = lock(&room);
    r.data.turn_id = "test-turn".into();
    r.edit_memory("remember", "Orion uses Atlas")?;
    r.edit_memory("remember", "Atlas has CI")?;
    let view = retention::View::new(&r.bank, "Orion Atlas".to_owned());
    let mut input = json!({});
    view.attach(&mut input);
    let ids = &input["memory_source_ids"];
    let answer = serde_json::from_value(json!({"reply":"ok","facts":[
        {"fact_type":"experience","text":"unverified"},
        {"fact_type":"world","text":"invented"},
        {"fact_type":"observation","text":"Orion uses CI","source_fact_ids":ids}
    ]}))?;
    r.propose(view.proposals(&answer, true));
    assert_eq!(r.data.lines.len(), 1);
    assert_eq!(r.data.lines[0].text, "Orion uses CI");
    r.edit_memory("forget", "Atlas has CI")?;
    assert!(r.data.lines.is_empty());
    assert_eq!(r.bank.facts(), ["Orion uses Atlas"]);
    r.state.record(RigCall {
        turn_id: "test-turn".into(),
        session_id: "one".into(),
        status: "done".into(),
        ..Default::default()
    });
    r.state.record(RigCall {
        turn_id: "test-turn".into(),
        session_id: "two".into(),
        status: "independent".into(),
        ..Default::default()
    });
    r.propose(vec![("transferred".into(), retention::Origin::Experience)]);
    assert!(r.data.lines.is_empty());
    Ok(())
}

#[test]
fn task_book_survives_reconnect() -> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let manager = Manager::default();
    let mut req = RigRequest {
        cwd: "test".into(),
        action: "schedule".into(),
        plan: Some(Box::new(crate::frames::RigPlan {
            goal: "synthetic-skill".into(),
            cadence: "daily".into(),
            zone: "America/New_York".into(),
            next_at: "2026-03-07T14:00:00Z"
                .parse::<jiff::Timestamp>()?
                .as_second(),
            policy: "read".into(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let at = req.plan.as_ref().ok_or("missing")?.next_at;
    let schedule = manager.dispatch(&backend, req.clone(), None, at - 1)?;
    let original = schedule.plans[0].clone();
    req.plan = Some(Box::new(original.clone()));
    req.action = "pause".into();
    let paused = manager.dispatch(&backend, req.clone(), None, at - 1)?;
    assert!(paused.plans[0].paused);
    assert!(
        manager
            .dispatch(&backend, req.clone(), None, at - 1)
            .is_err()
    );
    req.action = "resume".into();
    req.plan = Some(Box::new(paused.plans[0].clone()));
    manager.dispatch(&backend, req.clone(), None, at - 1)?;
    drop(manager);
    let fresh = Manager::default();
    let list = || {
        fresh.handle(
            &backend,
            RigRequest {
                cwd: "test".into(),
                action: "tasks".into(),
                ..Default::default()
            },
        )
    };
    fresh.tick(&backend, at - 1, true);
    assert!(list()?.tasks.is_empty());
    fresh.tick(&backend, at, false);
    fresh.tick(&backend, at, false);
    let result = until(list, |s| s.phase == "idle")?;
    assert_eq!(result.tasks.len(), 1);
    assert_eq!(result.tasks[0].status, "answered");
    assert_eq!(result.tasks[0].summary, "no skill");
    assert_eq!(result.plans[0].next_at, at + 23 * 3600);
    let mut cursor = 0;
    let alert = fresh.feed.next(&mut cursor).ok_or("missing alert")?;
    assert_eq!(alert.kind, "turn_completed");
    assert_eq!(fresh.locate(backend.as_ref(), &alert.key)?.task_cwd, "test");
    assert!(fresh.feed.next(&mut cursor).is_none());
    req.action = "cancel".into();
    req.plan = Some(Box::new(result.plans[0].clone()));
    assert!(fresh.handle(&backend, req)?.plans.is_empty());
    let after = Manager::default();
    after.tick(&backend, at + 7 * 86400, true);
    let snapshot = after.handle(
        &backend,
        RigRequest {
            cwd: "test".into(),
            action: "tasks".into(),
            ..Default::default()
        },
    )?;
    assert_eq!(result.tasks, snapshot.tasks);
    assert!(snapshot.plans.is_empty());
    Ok(())
}

#[test]
fn interrupted_runs_do_not_repeat_writes_or_delegation() -> Result<(), Box<dyn std::error::Error>> {
    for policy in ["review", "edit", "read"] {
        let fake = setup()?;
        let backend: Arc<dyn LocalBackend> = fake.clone();
        let manager = Manager::default();
        let draft = RigRequest {
            cwd: "test".into(),
            turn_id: "restart-1".into(),
            text: "synthetic-skill".into(),
            mode: "auto".into(),
            tool_policy: policy.into(),
            action: "send".into(),
            ..Default::default()
        };
        let at = tasks::now();
        let room = manager.room("test", &fake.root, backend.as_ref())?;
        lock(&room).book.admit(&draft, None, at)?;
        drop(room);
        drop(manager);
        let fresh = Manager::default();
        fresh.tick(&backend, at, true);
        let state = || {
            fresh.handle(
                &backend,
                RigRequest {
                    cwd: "test".into(),
                    action: "tasks".into(),
                    ..Default::default()
                },
            )
        };
        let runs = until(state, |s| s.phase == "idle")?.tasks;
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0].status,
            if policy == "read" {
                "answered"
            } else {
                "unknown"
            }
        );
        fresh.handle(&backend, draft)?;
        assert_eq!(state()?.tasks, runs);
        assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
    }
    Ok(())
}

#[test]
fn one_shot_and_late_weekdays() -> Result<(), Box<dyn std::error::Error>> {
    let backend: Arc<dyn LocalBackend> = setup()?;
    let m = Manager::default();
    let at = "2026-12-25T01:00:00Z"
        .parse::<jiff::Timestamp>()?
        .as_second();
    let mut plan = crate::frames::RigPlan {
        goal: "synthetic-skill".into(),
        cadence: "once".into(),
        zone: "Asia/Hong_Kong".into(),
        next_at: at,
        policy: "edit".into(),
        ..Default::default()
    };
    let create = |p| {
        m.dispatch(
            &backend,
            RigRequest {
                cwd: "test".into(),
                action: "schedule".into(),
                plan: Some(Box::new(p)),
                ..Default::default()
            },
            None,
            at - 1,
        )
    };
    assert!(create(plan.clone()).is_err());
    plan.policy = "read".into();
    create(plan.clone())?;
    plan.cadence = "weekdays".into();
    create(plan)?;
    let poll = || {
        m.handle(
            &backend,
            RigRequest {
                cwd: "test".into(),
                action: "tasks".into(),
                ..Default::default()
            },
        )
    };
    for _ in 0..3 {
        m.tick(&backend, at + 8 * 86400, false);
        until(poll, |s| s.phase == "idle")?;
    }
    let result = poll()?;
    assert_eq!(result.tasks.len(), 2);
    assert_eq!(result.plans.len(), 1);
    assert_eq!(result.plans[0].next_at, at + 10 * 86400);
    Ok(())
}

#[test]
fn task_alerts_require_opt_in_and_never_include_contents() -> Result<(), Box<dyn std::error::Error>>
{
    use crate::bridge::remote_handler::{RemoteConnection, RemoteHandler};
    let backend: Arc<dyn LocalBackend> = setup()?;
    let handler = Arc::new(RemoteHandler::new("test", backend.clone()));
    handler.rig.handle(
        &backend,
        RigRequest {
            cwd: "test".into(),
            action: "send".into(),
            mode: "auto".into(),
            text: "synthetic-skill".into(),
            turn_id: "alert-id".into(),
            tool_policy: "read".into(),
            ..Default::default()
        },
    )?;
    let tasks = until(
        || {
            handler.rig.handle(
                &backend,
                RigRequest {
                    cwd: "test".into(),
                    action: "tasks".into(),
                    ..Default::default()
                },
            )
        },
        |r| r.phase == "idle",
    )?;
    for opt_in in [false, true, true] {
        let mut connection = RemoteConnection::new(handler.clone(), "peer");
        let mut capabilities = vec![crate::session::CHAT_IDENTITY_CAPABILITY.to_string()];
        if opt_in {
            capabilities.push("rig_alerts_v1".into());
        }
        let hello = Frame {
            version: ProtocolVersion::V3,
            id: 1,
            body: Some(FrameBody::Hello(Hello {
                capabilities,
                ..Default::default()
            })),
            ..Default::default()
        };
        connection.process_request(hello).ok_or("missing hello")?;
        let frame = connection.next_event(Duration::ZERO)?;
        if !opt_in {
            assert!(frame.is_none());
            continue;
        }
        let frame = frame.ok_or("missing event")?;
        assert_eq!(frame.reply_to, 0);
        assert_eq!(frame, Frame::decode(&frame.encode())?);
        let Some(FrameBody::RigResp(mut data)) = frame.body else {
            return Err("missing body".into());
        };
        let event = data.alert.take().ok_or("missing notification")?;
        assert_eq!(data, RigResponse::default());
        assert_eq!(event.key, tasks.tasks[0].key);
        assert_eq!(event.kind, "turn_completed");
        assert!(connection.next_event(Duration::ZERO)?.is_none());
    }
    Ok(())
}

#[test]
fn model_import_requires_confirmation_and_persists_by_workspace()
-> Result<(), Box<dyn std::error::Error>> {
    fn catalog(data: &RigResponse) -> Result<&crate::frames::RigModelCatalog, &'static str> {
        data.model_catalog.as_deref().ok_or("missing catalog")
    }
    let fake = setup()?;
    fake.discovery.store(true, Ordering::Relaxed);
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let mut req = RigRequest {
        cwd: fake.root.to_string_lossy().into_owned(),
        action: "state".into(),
        ..Default::default()
    };
    let initial = manager.handle(&backend, req.clone())?;
    assert!(
        initial.model_id.is_empty() && catalog(&initial)?.models.is_empty(),
        "发现不能授权使用"
    );
    assert_eq!(catalog(&initial)?.importable_models.len(), 2);
    for action in ["suggest", "send", "resume", "schedule"] {
        let blocked = RigRequest {
            action: action.into(),
            text: "synthetic".into(),
            mode: "auto".into(),
            tool_policy: "read".into(),
            turn_id: "blocked-before-import".into(),
            model_id: "pi:test/one".into(),
            ..req.clone()
        };
        assert!(manager.handle(&backend, blocked).is_err(), "{action}");
    }
    req.action = "select_model".into();
    req.model_id = "pi:test/two".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.action = "import_model".into();
    req.model_id = "https://other.example/m".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    req.model_id = "pi:test/two".into();
    let chosen = manager.handle(&backend, RigRequest::decode(&req.encode())?)?;
    let chosen = RigResponse::decode(&chosen.encode())?;
    assert_eq!(chosen.model_id, req.model_id);
    assert_eq!(catalog(&chosen)?.models.len(), 1);
    assert_eq!(catalog(&chosen)?.importable_models.len(), 1);
    assert!(catalog(&chosen)?.models[0].current);
    assert!(
        manager.handle(&backend, req.clone()).is_err(),
        "不能重复导入"
    );
    req.model_id = "pi:test/one".into();
    let both = manager.handle(&backend, req.clone())?;
    assert_eq!(catalog(&both)?.models.len(), 2);
    req.model_id = "pi:test/two".into();
    req.action = "select_model".into();
    assert_eq!(
        manager.handle(&backend, req.clone())?.model_id,
        "pi:test/two"
    );
    req.action = "remove_model".into();
    req.model_id = "pi:test/one".into();
    assert_eq!(
        manager.handle(&backend, req.clone())?.model_id,
        "pi:test/two"
    );
    req.action = "import_model".into();
    let second = manager.handle(
        &backend,
        RigRequest {
            cwd: "test".into(),
            action: "state".into(),
            ..Default::default()
        },
    )?;
    assert!(catalog(&second)?.models.is_empty());
    let room = manager.room(&req.cwd, &fake.root, fake.as_ref())?;
    lock(&room).data.phase = "working".into();
    req.model_id = "pi:test/one".into();
    assert!(manager.handle(&backend, req.clone()).is_err());
    let restored = Manager::default();
    req.action = "state".into();
    assert_eq!(
        restored.handle(&backend, req.clone())?.model_id,
        "pi:test/two"
    );
    fake.offline.store(true, Ordering::Relaxed);
    let missing = restored.handle(&backend, req.clone())?;
    assert_eq!(catalog(&missing)?.unavailable_model_ids, ["pi:test/two"]);
    req.action = "remove_model".into();
    req.model_id = "pi:test/two".into();
    assert!(restored.handle(&backend, req.clone())?.model_id.is_empty());
    fake.offline.store(false, Ordering::Relaxed);
    req.action = "state".into();
    let after = Manager::default().handle(&backend, req)?;
    assert!(after.model_id.is_empty() && catalog(&after)?.models.is_empty());
    Ok(())
}

#[test]
fn dispatch_waits_for_current_final_reply_and_blocks_overlap()
-> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let worker = Worker {
        model_id: String::new(),
        cwd: "test".into(),
        backend: fake.clone(),
        room: Manager::default().room("test", &fake.root, fake.as_ref())?,
    };
    let task = || model::Task {
        request: "dispatch-test".into(),
        artifact: String::new(),
        tool: "pi".into(),
        instruction: "inspect".into(),
    };
    let ticket = worker.delegate(task(), 0, 0).ok_or("first dispatch")?;
    let mut call = lock(&worker.room).state.calls[0].clone();
    let message = |text: &str| Message {
        role: Role::Assistant,
        parts: vec![Part::Text(TextPart { text: text.into() })],
        ..Default::default()
    };
    fake.session.apply_message(message("progress"), 2, false);
    worker.observe(&mut call, 0, 0);
    assert_eq!(call.status, "starting");
    fake.session.set_running(true, 3);
    fake.session.apply_runtime_message(message("delivered"), 4);
    worker.observe(&mut call, 0, 0);
    assert_eq!(call.status, "working");
    assert!(worker.delegate(task(), 0, 0).is_none());
    assert!(
        worker
            .dispatch(&mut lock(&worker.room), 0, "other", String::new())
            .is_err()
    );
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    fake.session.set_running(false, 5);
    let result = worker
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(1))
        .ok_or("missing receipt")?;
    assert_eq!(
        (result.status.as_str(), result.preview.as_str()),
        ("done", "delivered")
    );
    assert!(lock(&worker.room).state.dispatch.ready());
    call.status = "starting".into();
    worker.observe(&mut call, fake.session.latest_seq(), 1);
    assert_eq!(
        call.status, "starting",
        "previous answer cannot release next dispatch"
    );
    Ok(())
}

#[test]
fn dispatch_timeout_blocks_replacement_agent() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let worker = Worker {
        model_id: String::new(),
        cwd: "test".into(),
        backend: fake.clone(),
        room: Manager::default().room("test", &fake.root, fake.as_ref())?,
    };
    let ticket = worker
        .delegate(
            model::Task {
                request: "dispatch-test".into(),
                artifact: String::new(),
                tool: "pi".into(),
                instruction: "inspect".into(),
            },
            0,
            0,
        )
        .ok_or("first dispatch")?;
    let result = worker
        .wait_for_agent(ticket, Instant::now())
        .ok_or("timeout")?;
    assert_eq!(result.status, "timeout");
    let mut r = lock(&worker.room);
    assert!(!r.state.dispatch.ready());
    assert!(worker.dispatch(&mut r, 0, "other", String::new()).is_err());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn partial_delivery_cannot_release_the_next_agent() -> Result<(), Box<dyn std::error::Error>> {
    let fake = setup()?;
    let worker = Worker {
        model_id: String::new(),
        cwd: "test".into(),
        backend: fake.clone(),
        room: Manager::default().room("test", &fake.root, fake.as_ref())?,
    };
    let task = || model::Task {
        request: "dispatch-test".into(),
        artifact: String::new(),
        tool: "pi".into(),
        instruction: "inspect".into(),
    };
    let ticket = worker.delegate(task(), 0, 0).ok_or("dispatch")?;
    fake.session.append_message(
        Role::Assistant,
        "half",
        "",
        vec![Part::Text(TextPart {
            text: "only half complete".into(),
        })],
        4,
    );
    let result = worker
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(5))
        .ok_or("receipt")?;
    assert_ne!(result.status, "done");
    assert!(worker.delegate(task(), 0, 0).is_none());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    let mut r = lock(&worker.room);
    let prior = r.ledger.last().ok_or("missing receipt")?.id.clone();
    assert!(
        !r.ledger
            .permits(&r.data.turn_id, "wrong-agent", Some(&RigCall::default()))
    );
    r.state.calls[0].instruction = "follow".into();
    let retry = worker.dispatch(&mut r, 0, "correction", String::new())?;
    drop(r);
    let result = worker
        .wait_for_agent(retry, Instant::now() + Duration::from_secs(5))
        .ok_or("retry receipt")?;
    assert_eq!(result.status, "done");
    let r = lock(&worker.room);
    assert_eq!(
        r.ledger.last().ok_or("retry")?.retry_of.as_ref(),
        Some(&prior)
    );
    assert!(r.ledger.permits(&r.data.turn_id, "next", None));
    Ok(())
}
