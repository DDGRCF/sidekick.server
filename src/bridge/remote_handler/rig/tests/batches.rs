//! 使用 Pi 的一条 assistant 消息触发真实 Worker。只使用合成文件和模拟审批。
use super::*;
use serde_json::Value;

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
        cwd,
        backend: fake,
        room,
        bin: "pi".into(),
        dir: String::new(),
    })
}
fn read(id: &str, path: &str) -> Value {
    json!({"id":id,"name":"read","arguments":{"path":path}})
}
fn write(id: &str, path: &str) -> Value {
    json!({"id":id,"name":"write","arguments":{"path":path,"content":"replacement"}})
}
fn execute(w: &Worker, raw: Value, policy: &str, left: &mut usize) -> Option<Value> {
    let input = json!({"tool_policy":policy,"reads_left":*left,"tasks_left":1,"tools":["pi"]});
    let mut catalog = tools::Catalog::new(&lock(&w.room));
    let answer = native::decide(input, |_| Some(raw.clone()))?;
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
        json!({"calls":[read("1","b"),write("2","a"),read("3","a"),
        {"id":"4","name":"read","arguments":{"offset":-1}},read("5","missing"),read("6","b")]}),
        "read",
        &mut left,
    )
    .ok_or("lost batch")?;
    assert_eq!(left, 2);
    let entries = rows.as_array().ok_or("missing receipts")?;
    assert_eq!(entries.len(), 6);
    for (i, row) in entries.iter().enumerate() {
        assert_eq!(row["call_id"], (i + 1).to_string());
        assert_eq!(row["error"], matches!(i, 1 | 3 | 4));
    }
    assert_eq!(rows[0]["result"]["text"], "beta");
    assert_eq!(rows[2]["result"]["text"], "alpha");
    assert_eq!(rows[5]["result"]["text"], "beta");
    assert!(!rows.to_string().contains("replacement"));
    Ok(())
}

#[test]
fn truncated_output_and_duplicate_ids_never_write() -> TestResult {
    let w = worker()?;
    let calls = json!([write("1", "a"), read("2", "b")]);
    let rows = execute(&w, json!({"calls":calls,"truncated":true}), "edit", &mut 8)
        .ok_or("missing receipts")?;
    assert_eq!(rows[0]["error"], true);
    assert_eq!(rows[1]["error"], true);
    assert!(
        execute(
            &w,
            json!({"calls":[write("1","a"),read("1","a")]}),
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
    let rows=execute(&w,json!({"calls":[write("1","a"),read("2","a"),
        {"id":"3","name":"parallel","arguments":{"calls":[{"name":"read","path":"a"},{"name":"read","path":"b"}]}},
        write("4","b")]}),"edit",&mut left).ok_or("no batch")?;
    assert_eq!(left, 0);
    assert_eq!(rows[0]["tool_call"], json!({"name":"write"}));
    assert_eq!(rows[1]["result"]["text"], "replacement");
    assert_eq!(rows[2]["result"][1]["text"], "beta");
    assert_eq!(rows[3]["error"], true);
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
        let data = json!({"calls":[write("1","a"),write("2","b"),read("3","b")]});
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
            assert!(rows.is_null());
        } else {
            assert_eq!(rows[0]["error"], action == "reject");
            assert_eq!(rows[1]["error"], true);
            assert_eq!(rows[2]["result"]["text"], "beta");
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
    let rows=execute(&w,json!({"calls":[
        {"name":"delegate","id":"1","arguments":{"reply":"go","tasks":[{"tool":"pi","instruction":"work"}]}},read("2","a")]}),"review",&mut 8).ok_or("missing outcome")?;
    assert_eq!(rows[0]["error"], true);
    assert_eq!(rows[1]["result"]["text"], "alpha");
    lock(&w.room).state.guidance += 1;
    let skipped = execute(
        &w,
        json!({"calls":[write("3","a"),read("4","b")]}),
        "edit",
        &mut 8,
    )
    .ok_or("missing skipped calls")?;
    assert_eq!(skipped[0]["error"], true);
    assert_eq!(skipped[1]["error"], true);
    assert_eq!(
        std::fs::read_to_string(PathBuf::from(&w.cwd).join("a"))?,
        "alpha"
    );
    Ok(())
}
