//! 使用一条原生工具消息触发真实 Worker。只使用合成文件和模拟审批。
use super::*;
use crate::bridge::rig_provider::Receipt;
use rig_core::{
    completion::{CompletionResponse, FinishReason},
    message::AssistantContent,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn worker() -> TestResult<Worker> {
    let fake = setup()?;
    let cwd = fake.root.to_string_lossy().into_owned();
    let room = Manager::default().room(&cwd, &fake.root, fake.as_ref())?;
    {
        let mut r = lock(&room);
        r.data.phase = "thinking".into();
        r.data.turn_id = "batch-test".into();
    }
    std::fs::write(fake.root.join("a"), "alpha")?;
    std::fs::write(fake.root.join("b"), "beta")?;
    Ok(Worker {
        model_id: String::new(),
        cwd,
        backend: fake,
        room,
    })
}
fn read(id: &str, path: &str) -> TestResult<AssistantContent> {
    fixture::tool(id, "read", json!({"path":path})).ok_or_else(|| "missing read".into())
}
fn write(id: &str, path: &str) -> TestResult<AssistantContent> {
    fixture::tool(id, "write", json!({"path":path,"content":"replacement"}))
        .ok_or_else(|| "missing write".into())
}
fn execute(
    w: &Worker,
    response: CompletionResponse,
    policy: &str,
    left: &mut usize,
) -> Option<Vec<Receipt>> {
    let input = json!({"tool_policy":policy,"reads_left":*left,"tasks_left":1,"tools":["pi"]});
    let mut catalog = tools::Catalog::new(&lock(&w.room));
    let answer = native::decide(native::prepare(input)?, |_| Ok(response.clone())).ok()?;
    w.run_batch(
        &mut catalog,
        batch::Turn {
            epoch: 0,
            guidance: 0,
            policy,
        },
        answer.batch,
        left,
    )
}

#[test]
fn ordered_results_keep_invalid_and_denied_slots() -> TestResult {
    let w = worker()?;
    let mut left = 8;
    let rows = execute(
        &w,
        fixture::response(vec![
            read("1", "b")?,
            write("2", "a")?,
            read("3", "a")?,
            fixture::tool("4", "read", json!({"offset":-1})).ok_or("missing read")?,
            read("5", "missing")?,
            read("6", "b")?,
        ]),
        "read",
        &mut left,
    )
    .ok_or("lost batch")?;
    assert_eq!(left, 2);
    assert_eq!(rows.len(), 6);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row.call.id.wire(), (i + 1).to_string());
        assert_eq!(row.error, matches!(i, 1 | 3 | 4));
    }
    assert_eq!(rows[0].result["text"], "beta");
    assert_eq!(rows[2].result["text"], "alpha");
    assert_eq!(rows[5].result["text"], "beta");
    assert!(rows[1].call.function.arguments.is_empty());
    Ok(())
}

#[test]
fn truncated_output_and_duplicate_ids_never_write() -> TestResult {
    let w = worker()?;
    let calls = fixture::response(vec![write("1", "a")?, read("2", "b")?]);
    let rows = execute(
        &w,
        calls.with_finish_reason(FinishReason::Length),
        "edit",
        &mut 8,
    )
    .ok_or("missing receipts")?;
    assert!(rows[0].error);
    assert!(rows[1].error);
    assert!(
        execute(
            &w,
            fixture::response(vec![write("1", "a")?, read("1", "a")?]),
            "edit",
            &mut 8
        )
        .is_none()
    );
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&w.cwd).join("a"))?,
        "alpha"
    );
    Ok(())
}

#[test]
fn sequential_effects_recheck_budget_and_redact_arguments() -> TestResult {
    let w = worker()?;
    let mut left = 4;
    let rows = execute(
        &w,
        fixture::response(vec![
            write("1", "a")?,
            read("2", "a")?,
            fixture::tool(
                "3",
                "parallel",
                json!({"calls":[{"name":"read","path":"a"},{"name":"read","path":"b"}]}),
            )
            .ok_or("missing parallel")?,
            write("4", "b")?,
        ]),
        "edit",
        &mut left,
    )
    .ok_or("no batch")?;
    assert_eq!(left, 0);
    assert!(rows[0].call.function.arguments.is_empty());
    assert_eq!(rows[1].result["text"], "replacement");
    assert_eq!(rows[2].result[1]["text"], "beta");
    assert!(rows[3].error);
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&w.cwd).join("b"))?,
        "beta"
    );
    Ok(())
}

#[test]
fn approvals_bind_each_effect_and_denial_or_stop_blocks_remaining_writes() -> TestResult {
    for action in ["reject", "approve", "stop"] {
        let w = worker()?;
        let data = fixture::response(vec![write("1", "a")?, write("2", "b")?, read("3", "b")?]);
        let root = PathBuf::from(&w.cwd);
        let w = Arc::new(w);
        let thread = w.clone();
        let join = std::thread::spawn(move || execute(&thread, data, "review", &mut 8));
        let mut last = String::new();
        for choice in if action == "approve" {
            vec!["approve", "reject"]
        } else {
            vec![action]
        } {
            let waiting = until(
                || Ok(lock(&w.room).snapshot()),
                |s| s.phase == "approval" && s.approval_id != last,
            )?;
            let req = RigRequest {
                turn_id: "batch-test".into(),
                approval_id: waiting.approval_id.clone(),
                action: choice.into(),
                ..Default::default()
            };
            last = waiting.approval_id;
            let mut room = lock(&w.room);
            room.control(&req)?;
            assert!(room.control(&req).is_err());
        }
        let rows = join
            .join()
            .map_err(|_| "thread failed")?
            .ok_or("missing outcome")?;
        if action == "stop" {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows[0].error, action == "reject");
            assert!(rows[1].error);
            assert_eq!(rows[2].result["text"], "beta");
        }
        assert_eq!(
            std::fs::read_to_string(root.join("a"))?,
            if action == "approve" {
                "replacement"
            } else {
                "alpha"
            }
        );
        assert_eq!(std::fs::read_to_string(root.join("b"))?, "beta");
    }
    Ok(())
}

#[test]
fn mixed_terminal_decisions_and_new_guidance_do_not_launch_effects() -> TestResult {
    let w = worker()?;
    let rows = execute(
        &w,
        fixture::response(vec![
            fixture::tool(
                "1",
                "delegate",
                json!({"reply":"go","tasks":[{"tool":"pi","instruction":"work"}]}),
            )
            .ok_or("missing delegate")?,
            read("2", "a")?,
        ]),
        "review",
        &mut 8,
    )
    .ok_or("missing outcome")?;
    assert!(rows[0].error);
    assert_eq!(rows[1].result["text"], "alpha");
    lock(&w.room).state.guidance += 1;
    let skipped = execute(
        &w,
        fixture::response(vec![write("3", "a")?, read("4", "b")?]),
        "edit",
        &mut 8,
    )
    .ok_or("missing skipped calls")?;
    assert!(skipped[0].error);
    assert!(skipped[1].error);
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&w.cwd).join("a"))?,
        "alpha"
    );
    Ok(())
}

#[test]
fn draft_is_visible_only_to_current_snapshot() -> TestResult {
    let worker = worker()?;
    let mut r = lock(&worker.room);
    r.state.draft = Some((r.state.epoch, r.state.guidance, "partial".into()));
    let snapshot = r.snapshot();
    assert_eq!(
        snapshot.lines.last().map(|l| l.text.as_str()),
        Some("partial")
    );
    assert!(r.data.lines.is_empty());
    assert!(r.context.dialogue().is_empty());
    r.state.guidance += 1;
    assert!(r.snapshot().lines.is_empty());
    r.state.guidance -= 1;
    r.state.epoch += 1;
    assert!(r.snapshot().lines.is_empty());
    Ok(())
}
