//! 远端启动、会话恢复与实时历史查询。
use super::{
    Backend, BridgeService, LaunchSpec, LocalError, Session, SessionBackend, binary_for_tool,
    live_session, lock, runtime_instance,
};

pub(super) fn start_remote(
    service: &BridgeService,
    request: &crate::frames::StartSessionRequest,
) -> Result<Session, LocalError> {
    use crate::frames::StartSessionRequestTarget as Target;
    let target = request
        .target
        .as_ref()
        .ok_or_else(|| LocalError::invalid("target required"))?;
    let tool = &request.tool;
    let resume = &request.resume_conversation_id;
    let allowed = match target {
        Target::Pty(_) => super::terminal::allows_terminal(service, tool),
        _ => service.config.validate_tool(tool),
    };
    if !allowed {
        return Err(LocalError::forbidden("tool is not enabled"));
    }
    let home = crate::home_from_env();
    let cwd = service
        .resolve_workspace(&request.cwd, &home)
        .map_err(|_| LocalError::forbidden("workspace unavailable"))?
        .to_string_lossy()
        .into_owned();
    match target {
        Target::Native(source) if !source.source_terminal_id.is_empty() => {
            if tool != "pi" || !resume.is_empty() {
                return Err(LocalError::invalid("无效的终端切换请求"));
            }
            service.take_over_pi(&source.source_terminal_id, &cwd)
        }
        Target::Fork(source) => {
            if tool != "codex" || !resume.is_empty() || source.conversation_id.trim().is_empty() {
                return Err(LocalError::invalid("invalid fork target"));
            }
            start_native(
                service,
                tool,
                &cwd,
                "",
                &super::random_instance_hex(),
                Some(&source.conversation_id),
                None,
            )
        }
        // 远端关闭只携带 SID。新建时也要分配实例，避免旧关闭请求命中新会话。
        // 恢复同一历史仍由 reserve_start 按工具和对话编号排重。
        Target::Native(_) => {
            service.start_session(tool, &cwd, resume, &super::random_instance_hex())
        }
        Target::AttachExisting(_) => {
            if resume.trim().is_empty() {
                return Err(LocalError::invalid("conversation required"));
            }
            let mut matches = service.raw_sessions()?.into_iter().filter(|session| {
                session.live
                    && session.tool == *tool
                    && session.cwd == cwd
                    && session
                        .conversation
                        .as_ref()
                        .is_some_and(|c| c.id == *resume)
            });
            let owner = matches
                .next()
                .ok_or_else(|| LocalError::not_found("no live owner"))?;
            if matches.next().is_some() {
                return Err(LocalError::unavailable("multiple live owners"));
            }
            Ok(owner)
        }
        Target::Pty(size) => {
            if !(1..=1000).contains(&size.cols) || !(1..=1000).contains(&size.rows) {
                return Err(LocalError::invalid("terminal dimensions must be 1..1000"));
            }
            if !resume.is_empty() {
                return Err(LocalError::unsupported("PTY resume unavailable"));
            }
            let program = match tool.as_str() {
                "shell" => crate::bridge::pty_stream::resolve_default_shell(
                    std::env::var("SHELL").ok().as_deref(),
                    |candidate| {
                        std::path::Path::new(candidate).is_absolute()
                            && super::executable_available(candidate)
                    },
                ),
                "codex" | "claude" | "opencode" | "pi" | "omp" | "grok" | "devin" | "agy"
                | "antigravity" => binary_for_tool(tool),
                _ => return Err(LocalError::unsupported("unsupported terminal tool")),
            };
            if !super::executable_available(&program) {
                return Err(LocalError::unavailable(
                    "终端工具未安装或不在工作站 PATH 中",
                ));
            }
            let instance = super::random_instance_hex();
            let sid = crate::sid::generate_sid(tool, &cwd, &home, &cwd, Some(&instance))
                .map_err(|_| LocalError::invalid("invalid session identity"))?;
            let _guard = service.reserve_start(&sid, tool, "", false)?;
            let mux = service
                .mux
                .start(&crate::mux::StartSpec {
                    sid: sid.clone(),
                    cwd: cwd.clone(),
                    cmd: vec![program],
                    env: super::terminal::terminal_env(),
                    cols: size.cols,
                    rows: size.rows,
                    ..Default::default()
                })
                .map_err(BridgeService::map_mux_error)?;
            let record = crate::state::Record {
                key: sid,
                tool: tool.clone(),
                cwd,
                instance_id: instance,
                ..Default::default()
            };
            if crate::state::save(&service.state_dir, &record).is_err() {
                service
                    .mux
                    .stop(&mux.id)
                    .map_err(BridgeService::map_mux_error)?;
                return Err(LocalError::internal("无法保存终端工作目录"));
            }
            Ok(Session {
                id: mux.id,
                tool: mux.tool,
                cwd: mux.cwd,
                backend: mux.backend,
                live: !mux.dead,
                instance_id: mux.instance_id,
                ..Default::default()
            })
        }
    }
}

pub(super) fn start_session(
    service: &BridgeService,
    tool: &str,
    cwd: &str,
    resume: &str,
    instance: &str,
) -> Result<Session, LocalError> {
    start_native(service, tool, cwd, resume, instance, None, None)
}

pub(super) fn start_native(
    service: &BridgeService,
    tool: &str,
    cwd: &str,
    resume: &str,
    instance: &str,
    fork: Option<&str>,
    source_terminal: Option<&str>,
) -> Result<Session, LocalError> {
    if !service.validate_tool(tool) {
        return Err(LocalError::forbidden("tool is not enabled"));
    }
    let home = crate::home_from_env();
    let workspace = service
        .resolve_workspace(cwd, &home)
        .map_err(|_| LocalError::forbidden("cwd is outside configured workspaces"))?;
    let cwd = workspace.to_string_lossy().into_owned();
    let tool = crate::runtime::local_thinking::canonical_tool(tool);
    let instance = runtime_instance(instance, resume);
    let sid = crate::sid::generate_sid(
        &tool,
        &cwd,
        &home,
        &cwd,
        (!instance.is_empty()).then_some(instance.as_str()),
    )
    .map_err(|_| LocalError::invalid("could not create session id"))?;
    let _start_guard = service.reserve_start(&sid, &tool, resume, true)?;
    if !resume.is_empty() {
        // Pi 接管只豁免已经核对过进程和快照的来源，其他活跃终端仍然排他。
        let mut terminals = service.mux_sessions()?;
        terminals.retain(|t| Some(t.id.as_str()) != source_terminal);
        let records = service.mux_records(&terminals);
        if crate::bridge::leases::find_mux_conversation_owner(&tool, resume, &records, &terminals)
            .is_some()
        {
            return Err(LocalError::unavailable(
                "此对话已在终端运行，请连接现有会话",
            ));
        }
    }
    let mode = crate::runtime::local_mode::resolve_local_default_runtime_mode(
        &tool,
        &workspace,
        &service.config.default_runtime_mode,
        &service.config.tool_runtime_modes,
        &home,
    );

    let seed = service.resume_messages(&tool, fork.unwrap_or(resume), &workspace, &home)?;
    let launch = LaunchSpec {
        sid: sid.clone(),
        tool: tool.clone(),
        cwd: cwd.clone(),
        instance_id: instance,
        resume_conversation: resume.to_owned(),
        initial_messages: seed.messages,
        now_ms: BridgeService::now_ms(),
    };
    service.launch_reserved(launch, mode, seed.usage, seed.rollout, fork)
}

pub(super) fn get_messages_page_anchored(
    service: &BridgeService,
    tool: &str,
    conv: &str,
    after: u64,
    before: u64,
    limit: u32,
    anchor: Option<&crate::history::MessageAnchor>,
) -> Result<crate::history::AnchoredPage, LocalError> {
    if !service.config.validate_tool(tool) {
        return Err(LocalError::forbidden("tool is not enabled"));
    }
    if conv.trim().is_empty() {
        return Err(LocalError::invalid("missing conversation id"));
    }
    let tool = crate::runtime::local_thinking::canonical_tool(tool);
    let session = live_session(&lock(&service.agents), &tool, conv);
    if let Some(session) = session.filter(|s| !s.history_only()) {
        let first = session.first_seq();
        let older = first > 1
            && ((before > 0 && before <= first) || (before == 0 && after > 0 && after < first));
        let (mut messages, has_more, latest_seq, rewritten) = if older {
            let (handle, _) = service
                .history
                .find(&tool, conv)
                .map_err(BridgeService::map_history_error)?;
            let snapshot = service
                .history
                .snapshot(&handle)
                .map_err(BridgeService::map_history_error)?;
            session.prefix_page(&snapshot, after, before, limit, anchor)
        } else {
            session.messages_page_anchored(after, before, limit, anchor)
        };
        let cwd = session.cwd();
        for message in &mut messages {
            service.media.attach_files(&cwd, message);
        }
        return Ok(crate::history::AnchoredPage {
            messages,
            has_more,
            latest_seq,
            rewritten,
        });
    }
    let mut page = service
        .history
        .get_messages_page_anchored(&tool, conv, after, before, limit, anchor)
        .map_err(BridgeService::map_history_error)?;
    for message in &mut page.messages {
        service.media.attach_files(&page.cwd, message);
    }
    Ok(crate::history::AnchoredPage {
        messages: page.messages,
        has_more: page.has_more,
        latest_seq: page.latest_seq,
        rewritten: page.rewritten,
    })
}
