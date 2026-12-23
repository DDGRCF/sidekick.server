//! PTY 资源和终端模式切换。
use super::{
    Arc, Backend, BridgeService, LocalError, SessionBackend, TerminalBackend, binary_for_tool,
    executable_available, lock, random_instance_hex, state,
};

pub(super) fn pty_write(service: &BridgeService, id: &str, data: &[u8]) -> Result<(), LocalError> {
    if data.is_empty() {
        return Ok(());
    }
    let pty = { lock(&service.ptys).get(id).cloned() };
    if let Some(pty) = pty {
        return pty
            .write(data)
            .map_err(|error| LocalError::new(error.code, error.message));
    }
    // 复用器会话只能粘贴文本；控制字节需要真实 PTY（尚未接入）。
    if data
        .iter()
        .any(|byte| *byte < 0x20 && *byte != b'\t' && *byte != b'\n')
    {
        return Err(LocalError::unsupported(
            "raw pty control bytes require a native pty session",
        ));
    }
    let text = String::from_utf8_lossy(data);
    service
        .mux
        .input(id, &text, false, false)
        .map_err(BridgeService::map_mux_error)
}

pub(super) fn pty_resize(
    service: &BridgeService,
    id: &str,
    cols: u32,
    rows: u32,
    _force: bool,
) -> Result<(), LocalError> {
    let pty = { lock(&service.ptys).get(id).cloned() };
    if let Some(pty) = pty {
        let (current_cols, current_rows, _) = pty.meta();
        let decision = crate::bridge::pty_stream::resolve_resize(
            cols,
            rows,
            current_cols,
            current_rows,
            0,
            0,
            _force,
        );
        return pty
            .resize(decision)
            .map(|_| ())
            .map_err(|error| LocalError::new(error.code, error.message));
    }
    let (cols, rows) = crate::bridge::pty_stream::clamp_pty_dimensions(cols, rows);
    service
        .mux
        .resize_window(id, cols, rows)
        .map_err(BridgeService::map_mux_error)
}

// 独立 Shell 是工作站内置终端。启动和挂接都要另行校验工作目录。
pub(super) fn allows_terminal(service: &BridgeService, tool: &str) -> bool {
    tool == "shell" || service.config.validate_tool(tool)
}

pub(super) fn open_pty(service: &BridgeService, id: &str) -> Result<(), LocalError> {
    if lock(&service.ptys).contains_key(id) {
        return Ok(());
    }
    let target = service
        .mux
        .list()
        .map_err(BridgeService::map_mux_error)?
        .into_iter()
        .find(|s| s.id == id && !s.dead);
    let (cwd, command, env) = if let Some(target) = target {
        if !allows_terminal(service, &target.tool) {
            return Err(LocalError::forbidden("terminal tool is not enabled"));
        }
        // setsid 清空环境，容器里的 tmux 依赖独立的 PATH 与动态库目录。
        let env = [
            "PATH",
            "HOME",
            "LD_LIBRARY_PATH",
            "TMUX_TMPDIR",
            "TERMINFO",
            "TERMINFO_DIRS",
        ]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
        .collect::<Vec<_>>();
        (target.cwd, service.mux.attach_args(id), env)
    } else {
        if service.live_agent(id).is_some() {
            return Err(LocalError::unavailable("请先将对话切换到终端"));
        }
        // 失效的 Agent 记录不应打开一个与原会话无关的 shell。
        let record = state::read(&service.state_dir, id)
            .filter(|r| r.tool == "shell")
            .ok_or_else(|| LocalError::not_found("terminal session not found"))?;
        let shell = crate::bridge::pty_stream::resolve_default_shell(
            std::env::var("SHELL").ok().as_deref(),
            |p| std::path::Path::new(p).exists(),
        );
        (record.cwd, vec![shell], Vec::new())
    };
    let workspace = service
        .resolve_workspace(&cwd, &crate::home_from_env())
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    let (program, args) = command
        .split_first()
        .ok_or_else(|| LocalError::internal("terminal command missing"))?;
    let pty = crate::bridge::pty_stream::PtyAttachment::open(
        program,
        args,
        &workspace,
        &crate::bridge::pty_stream::pty_attach_env(&env),
        120,
        40,
    )
    .map_err(|error| LocalError::new(error.code, error.message))?;
    lock(&service.ptys)
        .entry(id.to_owned())
        .or_insert_with(|| Arc::new(pty));
    Ok(())
}

pub(super) fn read_pty(
    service: &BridgeService,
    id: &str,
    max: usize,
) -> Result<Option<(Vec<u8>, u32, u32)>, LocalError> {
    let pty = { lock(&service.ptys).get(id).cloned() };
    let Some(pty) = pty else {
        return Ok(None);
    };
    match pty.poll_chunk(max) {
        Ok(Some(buffer)) if buffer.is_empty() => Ok(None),
        Ok(Some(buffer)) => {
            let (cols, rows, _) = pty.meta();
            Ok(Some((buffer, cols, rows)))
        }
        Ok(None) => {
            service.close_pty(id);
            Err(LocalError::unavailable("terminal closed"))
        }
        Err(error) => {
            lock(&service.ptys).remove(id);
            pty.close();
            Err(LocalError::new(error.code, error.message))
        }
    }
}

pub(super) fn handover_session(
    service: &BridgeService,
    request: &crate::frames::HandoverSessionRequest,
) -> Result<crate::frames::HandoverSessionResponse, LocalError> {
    use crate::bridge::handover;
    let source_sid = request.source_session_id.trim();
    if source_sid.is_empty() {
        return Err(LocalError::invalid("source_session_id is required"));
    }
    if request.target_tool.trim().is_empty() && request.target_session_id.trim().is_empty() {
        return Err(LocalError::invalid(
            "target_tool or target_session_id is required",
        ));
    }
    let note = request.handover_note.trim();
    if !handover::note_within_limit(note) {
        return Err(LocalError::invalid("handover note too large"));
    }
    if !request.target_session_id.trim().is_empty()
        && request.target_session_id.trim() == source_sid
    {
        return Err(LocalError::invalid(
            "target session must differ from source",
        ));
    }

    let source = service
        .live_agent(source_sid)
        .map(|agent| agent.agent().session());
    let (source_tool, source_cwd) = if let Some(session) = &source {
        (session.tool(), session.cwd())
    } else {
        let record = super::saved_session(&service.state_dir, source_sid)
            .ok_or_else(|| LocalError::not_found("source session workspace not found"))?;
        (record.tool, record.cwd)
    };
    let home = crate::home_from_env();
    let workspace = service
        .resolve_workspace(&source_cwd, &home)
        .map_err(|_| LocalError::forbidden("source workspace is not allowlisted"))?;

    // 只读指定 SID 的尾窗。新会话可能还没有原生对话 ID，不能按空 ID 回查其他会话。
    let context = if !request.include_context {
        String::new()
    } else if let Some(session) = source {
        let messages = if session.history_only() {
            service
                .history
                .get_messages_page(&source_tool, &session.conversation_id(), 0, 0, 200)
                .map(|page| page.0)
                .unwrap_or_default()
        } else {
            session.messages_page(0, 0, 200).0
        };
        handover::collect_context_from_messages(&messages)
    } else {
        service
            .capture(source_sid, handover::MAX_CAPTURE_LINES as i64)
            .map(|(text, _, _)| handover::collect_context_from_capture(&text))
            .unwrap_or_default()
    };
    if note.is_empty() && context.is_empty() {
        return Err(LocalError::invalid(
            "没有可移交的内容，请填写移交指令或等待来源会话产生正文",
        ));
    }
    let mut prompt = format!(
        "[Sidekick Handover]\nsource_agent: {source_tool}\nsource_session_id: {source_sid}\nsource_workspace: {}",
        workspace.display()
    );
    if !context.is_empty() {
        prompt.push_str("\n\n[最近上下文，仅供参考]\n");
        prompt.push_str(&context);
    }
    if !note.is_empty() {
        prompt.push_str("\n\n[移交指令]\n");
        prompt.push_str(note);
    }
    if prompt.len() > service.max_input_bytes() {
        return Err(LocalError::invalid("移交内容超出输入长度限制，请缩短指令"));
    }

    // 目标：指向现有会话时必须存在；否则按 target_tool 启动新会话。
    let target_id = if !request.target_session_id.trim().is_empty() {
        request.target_session_id.trim().to_owned()
    } else {
        service
            .start_session(
                request.target_tool.trim(),
                &workspace.to_string_lossy(),
                "",
                &random_instance_hex(),
            )?
            .id
    };
    let agent = service
        .live_agent(&target_id)
        .ok_or_else(|| LocalError::not_found("target session not found"))?;
    agent
        .send_prompt(&prompt)
        .map_err(BridgeService::map_runtime_error)?;
    let target = BridgeService::runtime_session(&agent);
    Ok(crate::frames::HandoverSessionResponse {
        target_session: Some(Box::new(target)),
        handed_over_prompt: prompt,
    })
}

pub(super) fn switch_to_terminal(
    service: &BridgeService,
    request: &crate::frames::SwitchToTerminalRequest,
) -> Result<crate::frames::SwitchToTerminalResponse, LocalError> {
    let sid = request.session_id.trim();
    if sid.is_empty() {
        return Err(LocalError::invalid("session_id is required"));
    }
    let (cols, rows) = crate::bridge::pty_stream::clamp_pty_dimensions(request.cols, request.rows);
    let agent = service.live_agent(sid);
    let Some(agent) = agent else {
        // 非 headless 会话：已存在的终端会话直接返回现状，不重启。
        if let Ok(sessions) = service.list_sessions()
            && let Some(session) = sessions.into_iter().find(|session| session.id == sid)
        {
            return Ok(crate::frames::SwitchToTerminalResponse {
                session: Some(Box::new(session)),
            });
        }
        return Err(LocalError::not_found("session not found"));
    };
    let session = agent.agent().session();
    if session.config().is_running {
        return Err(LocalError::unavailable(
            "会话正在运行，等本轮结束后再切换终端（切换会重启 agent 进程）",
        ));
    }
    let tool = session.tool();
    if !service.config.validate_tool(&tool) {
        return Err(LocalError::forbidden("tool is not allowlisted"));
    }
    let home = crate::home_from_env();
    let workspace = service
        .resolve_workspace(&session.cwd(), &home)
        .map_err(|error| LocalError::forbidden(error.to_string()))?;
    if !executable_available(service.mux.binary_path())
        || !crate::platform::terminal::available(executable_available)
        || !executable_available(&binary_for_tool(&tool))
    {
        return Err(LocalError::unavailable("终端启动程序不可用"));
    }
    service.mux.list().map_err(BridgeService::map_mux_error)?;
    let mut conversation = session.conversation_id();
    // Pi 在第一轮完成前可能只有内存中的会话号，不能用它恢复不存在的文件。
    if tool == "pi"
        && session.latest_seq() == 0
        && service.history.find(&tool, &conversation).is_err()
    {
        conversation.clear();
    }
    let original = session.proto_session();
    let instance = random_instance_hex();
    let new_sid = crate::sid::generate_sid(
        &tool,
        &session.cwd(),
        &home,
        &session.cwd(),
        Some(&instance),
    )
    .map_err(|_| LocalError::invalid("could not create session id"))?;
    let (program, args) = terminal_command(&tool, &conversation);
    let mut cmd = vec![program];
    cmd.extend(args);
    let mut env = terminal_env();
    if tool == "pi" {
        service.prepare_pi_terminal(&instance, &mut cmd, &mut env)?;
    }
    // 热切换是进程接力：先停掉 RPC 进程，等写锁释放，再用新实例启动终端会话。
    let _transfer = {
        let mut agents = lock(&service.agents);
        let mut starting = lock(&service.starting);
        if starting.contains_key(sid)
            || !agents
                .get(sid)
                .is_some_and(|a| Arc::ptr_eq(&a.agent(), &agent.agent()))
            || session.config().is_running
        {
            return Err(LocalError::unavailable("会话状态已变化，请重试"));
        }
        // RPC 退出到终端状态落盘之间，恢复请求也必须看到该对话已被占用。
        starting.insert(
            sid.to_owned(),
            (!conversation.is_empty()).then(|| super::ResumeKey {
                tool: tool.clone(),
                conversation: conversation.clone(),
            }),
        );
        agents.remove(sid);
        super::StartGuard {
            starting: &service.starting,
            sid: sid.to_owned(),
        }
    };
    agent.close("switched to terminal");
    wait_writer_lock_released(&service.state_dir, &tool, &conversation);
    let cwd = workspace.to_string_lossy().into_owned();
    let started = service
        .mux
        .start(&crate::mux::StartSpec {
            sid: new_sid.clone(),
            cwd: cwd.clone(),
            cmd,
            env,
            mux_focus: false,
            cols,
            rows,
        })
        .map_err(BridgeService::map_mux_error)?;
    {
        state::save(
            &service.state_dir,
            &state::Record {
                key: new_sid.clone(),
                tool: tool.clone(),
                cwd: cwd.clone(),
                instance_id: instance,
                title: original.title.clone(),
                conversation: (!conversation.is_empty()).then(|| state::Conversation {
                    id: conversation.clone(),
                    provider: tool.clone(),
                    resumable: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .map_err(|_| LocalError::internal("终端已启动，会话标识保存失败"))?;
    }
    let session = crate::frames::Session {
        title: original.title,
        conversation: original
            .conversation
            .filter(|c| !conversation.is_empty() && c.id == conversation),
        id: new_sid,
        tool: started.tool,
        cwd: if started.cwd.is_empty() {
            cwd
        } else {
            started.cwd
        },
        instance_id: started.instance_id,
        backend: started.backend,
        live: !started.dead,
        attached_locally: started.attached_locally,
        last_activity_unix_ms: started.last_activity_unix_ms,
        ..Default::default()
    };
    Ok(crate::frames::SwitchToTerminalResponse {
        session: Some(Box::new(session)),
    })
}

fn wait_writer_lock_released(state_dir: &std::path::Path, tool: &str, conversation: &str) {
    std::thread::sleep(std::time::Duration::from_millis(250));
    if tool.trim().is_empty() || conversation.trim().is_empty() || state_dir.as_os_str().is_empty()
    {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    while std::time::Instant::now() < deadline {
        if crate::writerlock::status(state_dir, tool, conversation)
            != crate::writerlock::LockStatus::Active
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}

fn terminal_command(tool: &str, conversation: &str) -> (String, Vec<String>) {
    let binary = binary_for_tool(tool);
    let args = if conversation.trim().is_empty() {
        Vec::new()
    } else {
        let option = crate::bridge::workspace_context::resume_option(&binary);
        vec![option.to_owned(), conversation.to_owned()]
    };
    (binary, args)
}

/// tmux 服务可早于 Bridge 启动，显式传入当前工具搜索路径，保留终端颜色和编码。
pub(super) fn terminal_env() -> Vec<(String, Option<String>)> {
    let base = [
        "PATH",
        "HOME",
        "SHELL",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ]
    .into_iter()
    .filter_map(|key| std::env::var(key).ok().map(|value| (key.to_owned(), value)))
    .collect::<Vec<_>>();
    crate::bridge::pty_stream::pty_attach_env(&base)
        .into_iter()
        .map(|(key, value)| (key, Some(value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::terminal_command;

    #[test]
    fn terminal_uses_the_cli_binary_and_original_conversation() {
        for (tool, binary, flag) in [
            ("antigravity", "agy", "--conversation"),
            ("agy", "agy", "--conversation"),
            ("opencode", "opencode", "--session"),
            ("pi", "pi", "--session"),
            ("codex", "codex", "resume"),
            ("claude", "claude", "--resume"),
            ("omp", "omp", "--resume"),
            ("grok", crate::runtime::grok::program().as_str(), "--resume"),
            ("devin", "devin", "--resume"),
        ] {
            let (program, args) = terminal_command(tool, "thread-42");
            assert_eq!(program, binary, "工具 {tool} 的执行文件错误");
            assert_eq!(args, [flag, "thread-42"], "工具 {tool} 必须恢复原会话");
            assert_eq!(terminal_command(tool, ""), (binary.to_owned(), Vec::new()));
        }
    }
}

#[cfg(test)]
mod handover_tests {
    use super::*;
    use crate::bridge::service::{BridgeConfig, LaunchSpec, ManagedAgent, RuntimeError};
    use crate::frames::{HandoverSessionRequest, Message, Part, Role, TextPart};

    struct PromptSink(Arc<std::sync::Mutex<Vec<String>>>);

    impl crate::runtime::ChildProcess for PromptSink {
        fn write_line(&mut self, line: &str) -> Result<(), RuntimeError> {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line)
                && value["type"] == "prompt"
                && let Some(text) = value["message"].as_str()
            {
                lock(&self.0).push(text.to_owned());
            }
            Ok(())
        }

        fn kill(&mut self) -> Result<(), RuntimeError> {
            Ok(())
        }
    }

    #[test]
    fn handover_delivers_source_and_only_requested_recent_text()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("sk-handover-pi-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let cwd = dir.to_string_lossy().into_owned();
        let service = BridgeService::new(BridgeConfig {
            workspaces: vec![cwd.clone()],
            tools: vec!["pi".into()],
            state_dir: cwd.clone(),
            ..Default::default()
        })?;
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut writers = Vec::new();
        for sid in ["source", "target"] {
            let (reader, writer) = std::io::pipe()?;
            writers.push(writer);
            let pi = crate::runtime::pi::PiSession::start(
                LaunchSpec {
                    sid: sid.into(),
                    tool: "pi".into(),
                    cwd: cwd.clone(),
                    instance_id: String::new(),
                    resume_conversation: sid.into(),
                    initial_messages: vec![],
                    now_ms: 1,
                },
                Box::new(PromptSink(prompts.clone())),
                Box::new(std::io::BufReader::new(reader)),
                std::time::Duration::ZERO,
            );
            if sid == "source" {
                pi.agent().session().seed_messages(
                    (1..=210)
                        .map(|i| Message {
                            role: Role::User,
                            parts: vec![Part::Text(TextPart {
                                text: format!("msg-{i}"),
                            })],
                            ..Default::default()
                        })
                        .collect(),
                    1,
                );
            }
            lock(&service.agents).insert(sid.into(), ManagedAgent::Pi(pi));
        }
        for include_context in [false, true] {
            let result = service.handover_session(&HandoverSessionRequest {
                source_session_id: "source".into(),
                target_session_id: "target".into(),
                handover_note: "继续测试".into(),
                include_context,
                ..Default::default()
            })?;
            let prompt = result.handed_over_prompt;
            assert_eq!(*lock(&prompts), vec![prompt.clone()]);
            lock(&prompts).clear();
            assert!(prompt.contains("source_agent: pi"));
            assert!(prompt.contains("source_session_id: source"));
            assert!(prompt.contains(&format!("source_workspace: {cwd}")));
            assert!(prompt.contains("继续测试"));
            assert_eq!(prompt.contains("msg-210"), include_context);
            assert!(!prompt.contains("msg-200"));
        }
        drop(writers);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
