//! 通过隔离的假模型和内存会话核对委派、重连、转出与召回。
use super::*;
use crate::frames::{Frame, FrameBody, Hello, ProtocolVersion, Session, ToolInfo, Workspace};
use crate::local_rpc::{
    AgentBackend, HistoryBackend, RpcSessionHandle, SessionBackend, SessionRpcHandle,
    TerminalBackend, WorkspaceBackend,
};
use crate::session::{SessionSpec, SingleSession};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fake {
    root: PathBuf,
    session: Arc<SingleSession>,
    sends: AtomicUsize,
}
impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
impl HistoryBackend for Fake {}
impl AgentBackend for Fake {}
impl TerminalBackend for Fake {}
impl WorkspaceBackend for Fake {}
impl SessionBackend for Fake {
    fn rig_config(&self) -> Option<(PathBuf, String)> {
        Some((
            self.root.clone(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/bridge/rig-test.sh").into(),
        ))
    }
    fn hello_info(&self, _: &str) -> Hello {
        Hello {
            workspaces: vec![Workspace {
                cwd: "test".into(),
                ..Default::default()
            }],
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
        assert_eq!((id, conv, text), ("sid-pi", "conv-pi", "inspect"));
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
    let root = std::env::temp_dir().join(format!(
        "rig-test-{}",
        crate::bridge::service::random_instance_hex()
    ));
    std::fs::create_dir(&root)?;
    let fake = Arc::new(Fake {
        root,
        session: Arc::new(SingleSession::new(
            SessionSpec {
                sid: "sid-pi".into(),
                conversation_id: "conv-pi".into(),
                tool: "pi".into(),
                ..Default::default()
            },
            1,
        )),
        sends: AtomicUsize::default(),
    });
    let backend: Arc<dyn LocalBackend> = fake.clone();
    let manager = Manager::default();
    let mut req = RigRequest {
        action: "send".into(),
        mode: "auto".into(),
        text: "synthetic".into(),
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
    let bank = Bank::load(&memory::path(&fake.root, "test"))?;
    assert_eq!(bank.transfers().len(), 1);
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
