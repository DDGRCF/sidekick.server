//! 只使用内存成员和隔离工作区。模拟迟到、重启、无效凭证和验收失效。
use super::super::ledger::Verdict;
use super::*;
use crate::frames::ToolResultPart;
type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn worker(fake: &Arc<Fake>, turn: &str) -> TestResult<Worker> {
    let room = Manager::default().room("test", &fake.root, fake.as_ref())?;
    lock(&room).data.turn_id = turn.into();
    Ok(Worker {
        model_id: String::new(),
        cwd: "test".into(),
        backend: fake.clone(),
        room,
    })
}
fn task(id: &str) -> model::Task {
    model::Task {
        request: id.into(),
        artifact: String::new(),
        tool: "pi".into(),
        instruction: "inspect".into(),
    }
}
fn reply(fake: &Fake) {
    fake.session.append_message(
        Role::Assistant,
        "delivered",
        "",
        vec![Part::Text(TextPart {
            text: "delivered".into(),
        })],
        5,
    );
}
#[test]
fn restart_never_replays_an_unconfirmed_send() -> TestResult {
    let fake = setup()?;
    let first = worker(&fake, "turn-one")?;
    let _ticket = first.delegate(task("same"), 0, 0).ok_or("missing ticket")?;
    fake.session.set_running(true, 3);
    drop(first);
    let recovered = worker(&fake, "turn-two")?;
    assert!(!recovered.reconcile());
    assert!(recovered.delegate(task("next"), 0, 0).is_none());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    reply(&fake);
    fake.session.set_running(false, 6);
    assert!(recovered.reconcile());
    let again = worker(&fake, "turn-one")?;
    assert!(again.delegate(task("same"), 0, 0).is_none());
    let r = lock(&again.room);
    assert_eq!(r.ledger.last().ok_or("missing")?.verdict, Verdict::Released);
    let bytes = std::fs::read_to_string(r.file.with_extension("dispatch.json"))?;
    assert!(!bytes.contains("inspect") && !bytes.contains("delivered"));
    Ok(())
}

#[test]
fn failed_tool_result_overrules_a_positive_review() -> TestResult {
    let fake = setup()?;
    let w = worker(&fake, "turn-one")?;
    let ticket = w.delegate(task("first"), 0, 0).ok_or("dispatch")?;
    fake.session.append_message(
        Role::Assistant,
        "error",
        "",
        vec![Part::ToolResult(ToolResultPart {
            is_error: true,
            ..Default::default()
        })],
        3,
    );
    reply(&fake);
    let call = w
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(3))
        .ok_or("receipt")?;
    assert_eq!(call.status, "finished");
    assert!(w.delegate(task("next"), 0, 0).is_none());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn changed_delivery_blocks_the_dependent_step() -> TestResult {
    let fake = setup()?;
    let mut w = worker(&fake, "turn-one")?;
    let mut call = RigCall {
        tool: "pi".into(),
        instruction: "inspect".into(),
        session_id: "sid-pi".into(),
        conversation_id: "conv-pi".into(),
        ..Default::default()
    };
    let mut r = lock(&w.room);
    r.state.record(call.clone());
    let ticket = w.dispatch(&mut r, 0, "first", "report.md".into())?;
    drop(r);
    w.cwd = fake.root.to_str().ok_or("path")?.to_owned();
    reply(&fake);
    let path = fake.root.join("report.md");
    std::fs::write(&path, "first report")?;
    let result = w
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(3))
        .ok_or("receipt")?;
    assert_eq!(result.status, "done");
    assert!(w.delegate(task("first"), 0, 0).is_none());
    std::fs::write(&path, "changed report")?;
    assert!(w.delegate(task("second"), 0, 0).is_none());
    assert_eq!(
        lock(&w.room).ledger.last().ok_or("proof")?.verdict,
        Verdict::Stale
    );
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    call.status = "done".into();
    let mut r = lock(&w.room);
    r.state.record(call);
    assert!(w.dispatch(&mut r, 1, "retry", String::new()).is_err());
    Ok(())
}

#[test]
fn ledger_write_failure_never_sends_a_prompt() -> TestResult {
    let fake = setup()?;
    let w = worker(&fake, "turn-one")?;
    let path = lock(&w.room).file.with_extension("dispatch.json");
    std::fs::create_dir(path)?;
    assert!(w.delegate(task("first"), 0, 0).is_none());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 0);
    assert!(!lock(&w.room).state.dispatch.ready());
    Ok(())
}

#[test]
fn pi_error_between_polls_is_terminal_without_replay() -> TestResult {
    let fake = setup()?;
    let w = worker(&fake, "pi-error")?;
    let ticket = w.delegate(task("one"), 0, 0).ok_or("ticket")?;
    fake.session.set_running(true, 2);
    fake.session.append_message(
        Role::System,
        "notice",
        "",
        vec![Part::SystemEvent(crate::frames::SystemEventPart {
            kind: "turn_error".into(),
            is_error: true,
            ..Default::default()
        })],
        3,
    );
    fake.session.set_running(false, 4);
    let result = w
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(1))
        .ok_or("missing")?;
    assert_eq!(result.status, "failed");
    assert!(w.delegate(task("second"), 0, 0).is_none());
    assert_eq!(fake.sends.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn fast_empty_turn_is_settled_without_retry() -> TestResult {
    let fake = setup()?;
    let w = worker(&fake, "fast-empty")?;
    let ticket = w.delegate(task("one"), 0, 0).ok_or("ticket")?;
    fake.session.set_running(true, 2);
    fake.session.set_running(false, 3);
    let result = w
        .wait_for_agent(ticket, Instant::now() + Duration::from_secs(1))
        .ok_or("missing")?;
    assert_eq!(result.status, "finished");
    assert!(w.delegate(task("second"), 0, 0).is_none());
    Ok(())
}
