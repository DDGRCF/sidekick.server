//! 语义去重注册表：在途共享、成功缓存、失败不缓存、会话失效与 fd 反查。
#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use sidekick_core::bridge::operations::OpRegistry;
use sidekick_core::bridge::proc_conv::{
    collect_descendant_pids, extract_conv_id_from_fd_path, is_safe_conv_token,
    resolve_conv_id_from_pid,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionResult {
    id: String,
}

#[test]
fn executes_once_within_ttl() -> TResult {
    let registry = OpRegistry::new();
    let calls = AtomicU32::new(0);
    let first = registry.do_once("resume-x", 60_000, 1_000, 0, "sid-1", || {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(SessionResult {
            id: "sid-1".to_owned(),
        }))
    })?;
    assert_eq!(first.id, "sid-1");
    // TTL 内的重复请求直接重放，不再执行。
    let second = registry.do_once("resume-x", 60_000, 2_000, 0, "sid-1", || {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(SessionResult {
            id: "sid-2".to_owned(),
        }))
    })?;
    assert_eq!(second.id, "sid-1");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 过期后重新执行。
    let third = registry.do_once("resume-x", 60_000, 200_000, 0, "sid-2", || {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(SessionResult {
            id: "sid-2".to_owned(),
        }))
    })?;
    assert_eq!(third.id, "sid-2");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[test]
fn failures_are_never_cached() -> TResult {
    let registry = OpRegistry::new();
    let calls = AtomicU32::new(0);
    let error = registry
        .do_once("start-y", 60_000, 0, 0, "sid", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err::<Arc<SessionResult>, String>("boom".to_owned())
        })
        .err()
        .ok_or("应失败")?;
    assert_eq!(error, "boom");
    // 重试会重新执行（本次成功）。
    let retry = registry.do_once("start-y", 60_000, 0, 0, "sid", || {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(SessionResult {
            id: "sid".to_owned(),
        }))
    })?;
    assert_eq!(retry.id, "sid");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(registry.tracked(), 1);
    Ok(())
}

#[test]
fn zero_ttl_forgets_after_completion() -> TResult {
    let registry = OpRegistry::new();
    let calls = AtomicU32::new(0);
    for _ in 0..2 {
        registry.do_once("switch", 0, 0, 0, "", || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(SessionResult { id: "z".to_owned() }))
        })?;
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2, "ttl=0 只做在途共享");
    assert_eq!(registry.tracked(), 0);
    Ok(())
}

#[test]
fn in_flight_requests_share_one_execution() -> TResult {
    let registry = Arc::new(OpRegistry::new());
    let calls = Arc::new(AtomicU32::new(0));
    let (sender, receiver) = std::sync::mpsc::channel::<()>();

    let leader = {
        let registry = Arc::clone(&registry);
        let calls = Arc::clone(&calls);
        std::thread::spawn(move || {
            registry.do_once("handover", 0, 0, 0, "", || {
                calls.fetch_add(1, Ordering::SeqCst);
                // 等待跟随者到达后结束。
                let _ = receiver.recv();
                Ok(Arc::new(SessionResult {
                    id: "shared".to_owned(),
                }))
            })
        })
    };
    // 等首个执行真正开始。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while calls.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    let follower = {
        let registry = Arc::clone(&registry);
        let calls = Arc::clone(&calls);
        std::thread::spawn(move || {
            registry.do_once("handover", 0, 0, 5_000, "", || {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(Arc::new(SessionResult {
                    id: "second".to_owned(),
                }))
            })
        })
    };
    // 给跟随者时间进入等待，然后放行首个执行。
    std::thread::sleep(std::time::Duration::from_millis(100));
    sender.send(()).map_err(|_| "发送失败")?;

    let leader_result = leader
        .join()
        .map_err(|_| "leader 线程异常")?
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
    let follower_result = follower
        .join()
        .map_err(|_| "follower 线程异常")?
        .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
    assert_eq!(leader_result.id, "shared");
    assert_eq!(follower_result.id, "shared");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "只执行一次");
    Ok(())
}

#[test]
fn invalidate_session_drops_cached_results() -> TResult {
    let registry = OpRegistry::new();
    registry.do_once("resume-a", 60_000, 0, 0, "sid-a", || {
        Ok(Arc::new(SessionResult {
            id: "sid-a".to_owned(),
        }))
    })?;
    registry.do_once("resume-b", 60_000, 0, 0, "sid-b", || {
        Ok(Arc::new(SessionResult {
            id: "sid-b".to_owned(),
        }))
    })?;
    assert_eq!(registry.tracked(), 2);
    registry.invalidate_session("sid-a");
    assert_eq!(registry.tracked(), 1);
    // 空 id 是空操作。
    registry.invalidate_session("");
    assert_eq!(registry.tracked(), 1);
    Ok(())
}

#[test]
fn extracts_conversation_ids_from_fd_paths() {
    assert_eq!(
        extract_conv_id_from_fd_path(
            "antigravity",
            "/home/me/.gemini/antigravity-cli/conversations/conv-1.db-wal"
        ),
        "conv-1"
    );
    assert_eq!(
        extract_conv_id_from_fd_path("agy", "/home/me/.gemini/antigravity-cli/presence/p-9.lock"),
        "p-9"
    );
    assert_eq!(
        extract_conv_id_from_fd_path(
            "pi",
            "/home/me/.pi/agent/sessions/session_2026/deadbeef.jsonl"
        ),
        "deadbeef"
    );
    assert_eq!(
        extract_conv_id_from_fd_path("omp", "/home/me/.omp/agent/sessions/2026/session_abc.jsonl"),
        "abc"
    );
    assert_eq!(
        extract_conv_id_from_fd_path("grok", "/home/me/.grok/sessions/proj/conv-7/file.json"),
        "conv-7"
    );
    assert_eq!(
        extract_conv_id_from_fd_path("claude", "/home/me/.claude/projects/x/conv-3.jsonl"),
        "conv-3"
    );
    assert_eq!(
        extract_conv_id_from_fd_path(
            "codex",
            "/home/me/.codex/sessions/2026/rollout-1-2-3-4-123e4567-e89b-12d3-a456-426614174000.jsonl"
        ),
        "123e4567-e89b-12d3-a456-426614174000"
    );
    // 带 (deleted) 后缀与未知工具。
    assert_eq!(
        extract_conv_id_from_fd_path(
            "claude",
            "/home/me/.claude/projects/x/conv-4.jsonl (deleted)"
        ),
        "conv-4"
    );
    assert_eq!(extract_conv_id_from_fd_path("unknown", "/tmp/x"), "");
    assert_eq!(
        extract_conv_id_from_fd_path("claude", "/home/me/.claude/projects/x/a.txt"),
        ""
    );
}

#[test]
fn safe_tokens_and_pid_helpers() {
    assert!(is_safe_conv_token("abc-123"));
    for bad in ["", ".", "..", "a/b", "a\\b", "a b"] {
        assert!(!is_safe_conv_token(bad), "{bad:?}");
    }

    // 自身总在结果里；当前进程 pid 可用。
    let pid = std::process::id() as i32;
    let pids = collect_descendant_pids(pid, 8);
    assert_eq!(pids.first(), Some(&pid));
    assert!(collect_descendant_pids(0, 8).is_empty());
    assert!(collect_descendant_pids(pid, 0).is_empty());
    // 不存在的 pid：/proc 缺失时反查为空。
    assert_eq!(resolve_conv_id_from_pid("claude", 0), "");
    assert_eq!(resolve_conv_id_from_pid("claude", i32::MAX - 1), "");
}
