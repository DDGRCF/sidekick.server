//! `/btw` 旁路查询：命令识别、容量截断、提示词构造、一次性 CLI 调用。
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::time::Duration;

use sidekick_core::frames::{Message, Part, Role, TextPart, ToolCallPart};
use sidekick_core::runtime::btw::{
    BtwError, BtwInput, BtwRunOutput, BtwRunner, BtwTurn, MAX_CONTEXT_BYTES, MAX_HISTORY_BYTES,
    btw_command_spec, build_btw_prompt, build_btw_prompt_transcript, execute_btw,
    format_btw_history, format_btw_reply, head_utf8_safe, is_btw_command, tail_utf8_safe,
};

fn text_part(text: &str) -> Part {
    Part::Text(TextPart {
        text: text.to_owned(),
    })
}

fn message(role: Role, parts: Vec<Part>) -> Message {
    Message {
        role,
        parts,
        ..Default::default()
    }
}

#[test]
fn recognises_btw_command() {
    assert_eq!(is_btw_command("/btw"), Some(String::new()));
    assert_eq!(
        is_btw_command("/btw 这个函数干嘛的"),
        Some("这个函数干嘛的".to_owned())
    );
    assert_eq!(is_btw_command("/btwx"), None);
    assert_eq!(is_btw_command("hello /btw"), None);
}

#[test]
fn truncation_never_splits_characters() {
    let text = "中文测试";
    // 每字符 3 字节：4 字节窗口落在 8..12，起点不是字符边界时前进到 9。
    assert_eq!(tail_utf8_safe(text, 4), "试");
    assert_eq!(head_utf8_safe(text, 4), "中…");
    assert_eq!(tail_utf8_safe("abc", 10), "abc");
    assert_eq!(head_utf8_safe("abc", 0), "abc");
}

#[test]
fn transcript_skips_aside_and_tool_names() {
    let messages = vec![
        message(Role::User, vec![text_part("/btw 上一个旁白")]),
        message(Role::User, vec![text_part("真实问题"), text_part("")]),
        message(Role::Assistant, vec![text_part("> **[旁白 /btw]** 旧答案")]),
        message(
            Role::Assistant,
            vec![
                text_part("回答"),
                Part::ToolCall(ToolCallPart {
                    call_id: "c1".to_owned(),
                    name: "read".to_owned(),
                    input_json: r#"{"path":"a"}"#.to_owned(),
                    ..Default::default()
                }),
            ],
        ),
        message(Role::Tool, vec![text_part("工具输出应被忽略")]),
    ];
    let transcript = build_btw_prompt_transcript(&messages);
    assert!(!transcript.contains("上一个旁白"));
    assert!(!transcript.contains("旧答案"));
    assert!(!transcript.contains("工具输出应被忽略"));
    assert!(transcript.contains("User: 真实问题"));
    assert!(transcript.contains("Assistant: 回答\nTool call: read({\"path\":\"a\"})"));
}

#[test]
fn transcript_is_bounded_with_notice() {
    let payload = "x".repeat(MAX_CONTEXT_BYTES + 100);
    let transcript = build_btw_prompt_transcript(&[message(Role::User, vec![text_part(&payload)])]);
    assert!(transcript.starts_with("[Earlier context omitted; showing the last"));
    assert!(transcript.len() <= MAX_CONTEXT_BYTES + 200);
}

#[test]
fn history_is_bounded_and_labelled() {
    let turns: Vec<BtwTurn> = (0..15)
        .map(|index| BtwTurn {
            role: if index % 2 == 0 {
                "user".to_owned()
            } else {
                "ASSISTANT".to_owned()
            },
            text: format!("t{index}"),
        })
        .collect();
    let formatted = format_btw_history(&turns);
    // 最多 10 轮，取最后 10 条。
    assert!(!formatted.contains("User: t0"));
    assert!(formatted.contains("User: t14"));
    assert!(!formatted.contains("t4\n\n"));

    let huge = vec![BtwTurn {
        role: "user".to_owned(),
        text: "y".repeat(MAX_HISTORY_BYTES + 1),
    }];
    assert!(format_btw_history(&huge).starts_with("[Earlier side turns omitted.]\n"));

    assert_eq!(format_btw_history(&[]), "");
    assert_eq!(
        format_btw_history(&[BtwTurn {
            role: "user".to_owned(),
            text: "   ".to_owned()
        }]),
        ""
    );
}

#[test]
fn prompt_contains_context_quote_history_and_question() {
    let input = BtwInput {
        tool: "pi".to_owned(),
        model: String::new(),
        cwd: PathBuf::from("/tmp"),
        messages: vec![message(Role::User, vec![text_part("上下文")])],
        fallback_context: "兜底不应出现".to_owned(),
        question: "  这个是干嘛的  ".to_owned(),
        quote_author: "Alice".to_owned(),
        quote_excerpt: "引用片段".to_owned(),
        history: vec![BtwTurn {
            role: "user".to_owned(),
            text: "之前问过".to_owned(),
        }],
    };
    let prompt = build_btw_prompt(&input);
    assert!(prompt.contains("Do not invoke tools or modify files"));
    assert!(prompt.contains("User: 上下文"));
    assert!(!prompt.contains("兜底不应出现"), "有消息时不用兜底");
    assert!(prompt.contains("Quoted excerpt (from Alice):\n引用片段"));
    assert!(prompt.contains("Previous side-thread turns:\nUser: 之前问过"));
    assert!(prompt.ends_with("Side question:\n这个是干嘛的"));

    // 没有消息时用兜底上下文；没有作者时不带括号。
    let fallback = BtwInput {
        tool: "pi".to_owned(),
        fallback_context: "终端转录".to_owned(),
        question: "q".to_owned(),
        quote_excerpt: "片段".to_owned(),
        ..Default::default()
    };
    let prompt = build_btw_prompt(&fallback);
    assert!(prompt.contains("Session context:\n终端转录"));
    assert!(prompt.contains("Quoted excerpt:\n片段"));
    assert!(!prompt.contains("Side-thread"));
}

#[test]
fn command_specs_match_baseline_flags() -> Result<(), Box<dyn std::error::Error>> {
    let Some(pi) = btw_command_spec("pi", "m1") else {
        return Err("pi 应支持旁白查询".into());
    };
    assert_eq!(pi.binary, "pi");
    assert!(pi.positional);
    assert!(pi.args.contains(&"--no-session".to_owned()));
    assert!(pi.args.contains(&"--no-mcp".to_owned()));
    assert!(
        pi.args
            .ends_with(&["--model".to_owned(), "m1".to_owned(), "--".to_owned()])
    );

    let Some(codex) = btw_command_spec("codex", "") else {
        return Err("codex 应支持旁白查询".into());
    };
    assert!(!codex.positional);
    assert!(codex.args.contains(&"exec".to_owned()));
    assert_eq!(codex.args.last(), Some(&"-".to_owned()));
    assert_eq!(
        btw_command_spec("codex", "gpt").map(|spec| spec.args),
        Some(vec![
            "exec".to_owned(),
            "--ephemeral".to_owned(),
            "--skip-git-repo-check".to_owned(),
            "-s".to_owned(),
            "read-only".to_owned(),
            "-m".to_owned(),
            "gpt".to_owned(),
            "-".to_owned(),
        ])
    );

    let Some(opencode) = btw_command_spec("opencode", "") else {
        return Err("opencode 应支持旁白查询".into());
    };
    assert_eq!(opencode.args, vec!["run", "--title", "sidekick btw", "--"]);

    assert!(btw_command_spec("unknown", "").is_none());
    Ok(())
}

struct StubRunner {
    output: Result<BtwRunOutput, String>,
    seen: std::rc::Rc<std::cell::RefCell<(Vec<String>, String)>>,
}

impl BtwRunner for StubRunner {
    fn run(
        &self,
        spec: &sidekick_core::runtime::btw::BtwCommandSpec,
        cwd: &std::path::Path,
        prompt: &str,
        _timeout: Duration,
    ) -> Result<BtwRunOutput, String> {
        assert_eq!(cwd, std::path::Path::new("/tmp"));
        if spec.positional {
            assert!(!spec.args.is_empty());
        }
        *self.seen.borrow_mut() = (spec.args.clone(), prompt.to_owned());
        self.output.clone()
    }
}

#[test]
fn execute_rejects_empty_question_and_unsupported_tool() {
    let runner = StubRunner {
        output: Ok(BtwRunOutput::default()),
        seen: Default::default(),
    };
    let empty = BtwInput {
        tool: "pi".to_owned(),
        question: "  ".to_owned(),
        ..Default::default()
    };
    assert_eq!(execute_btw(&runner, &empty), Err(BtwError::EmptyQuestion));

    let unsupported = BtwInput {
        tool: "unknown".to_owned(),
        question: "q".to_owned(),
        ..Default::default()
    };
    assert_eq!(
        execute_btw(&runner, &unsupported),
        Err(BtwError::Unsupported("unknown".to_owned()))
    );
}

#[test]
fn execute_pass_through_success_failure_and_timeout() {
    let seen = std::rc::Rc::new(std::cell::RefCell::new((Vec::new(), String::new())));
    let success = StubRunner {
        output: Ok(BtwRunOutput {
            stdout: "  答案  \n".to_owned(),
            stderr: String::new(),
            exit_code: Some(0),
        }),
        seen: seen.clone(),
    };
    let input = BtwInput {
        tool: "pi".to_owned(),
        cwd: PathBuf::from("/tmp"),
        question: "为什么".to_owned(),
        ..Default::default()
    };
    assert_eq!(execute_btw(&success, &input), Ok("答案".to_owned()));
    assert!(seen.borrow().1.contains("Side question:\n为什么"));

    // 空白输出给固定占位。
    let blank = StubRunner {
        output: Ok(BtwRunOutput {
            stdout: "  \n".to_owned(),
            stderr: String::new(),
            exit_code: Some(0),
        }),
        seen: Default::default(),
    };
    assert_eq!(execute_btw(&blank, &input), Ok("（无回答内容）".to_owned()));

    // 非零退出带 stderr。
    let failed = StubRunner {
        output: Ok(BtwRunOutput {
            stdout: String::new(),
            stderr: "boom\n".to_owned(),
            exit_code: Some(2),
        }),
        seen: Default::default(),
    };
    assert_eq!(
        execute_btw(&failed, &input),
        Err(BtwError::Failed("boom".to_owned()))
    );

    // 超时映射。
    let timeout = StubRunner {
        output: Err("timeout".to_owned()),
        seen: Default::default(),
    };
    assert_eq!(execute_btw(&timeout, &input), Err(BtwError::TimedOut));

    // 启动失败映射。
    let spawn = StubRunner {
        output: Err("pi: not found".to_owned()),
        seen: Default::default(),
    };
    assert_eq!(
        execute_btw(&spawn, &input),
        Err(BtwError::Spawn("pi: not found".to_owned()))
    );
}

#[test]
fn reply_rendering_matches_baseline() {
    assert_eq!(
        format_btw_reply("为什么", &Ok("因为".to_owned())),
        "> **[旁白 /btw]** 为什么\n\n因为"
    );
    assert_eq!(
        format_btw_reply("为什么", &Err(BtwError::TimedOut)),
        "[旁白 /btw] 旁白查询超时（90s）"
    );
}
