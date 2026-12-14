//! 帧分派：同键 FIFO、异键并发、空键并发与顺序键分类。
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sidekick_core::bridge::dispatch::{FrameDispatcher, frame_order_key};
use sidekick_core::frames::{
    CompactSessionRequest, Frame, FrameBody, HandoverSessionRequest, InputRequest, KeysRequest,
    PtyWriteRequest, SetAgentDefaultRequest, SetSessionConfigRequest, StartSessionRequest,
    StopSessionRequest, SubscribeRequest, UploadMediaRequest,
};

type TResult = Result<(), Box<dyn std::error::Error>>;

fn wait_until(condition: impl Fn() -> bool, what: &str) -> TResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        if Instant::now() > deadline {
            return Err(format!("等待 {what} 超时").into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

#[test]
fn per_key_order_is_preserved() -> TResult {
    const KEYS: usize = 4;
    const PER_KEY: usize = 50;
    let dispatcher = Arc::new(FrameDispatcher::new());
    let executed: Arc<Mutex<BTreeMap<String, Vec<usize>>>> = Arc::new(Mutex::new(BTreeMap::new()));

    let mut handles = Vec::new();
    for key_index in 0..KEYS {
        let key = format!("key-{key_index}");
        let dispatcher = Arc::clone(&dispatcher);
        let executed = Arc::clone(&executed);
        handles.push(std::thread::spawn(move || {
            for index in 0..PER_KEY {
                let job_key = key.clone();
                let executed = Arc::clone(&executed);
                dispatcher.dispatch(
                    &key,
                    Box::new(move || {
                        let mut guard = match executed.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        guard.entry(job_key.clone()).or_default().push(index);
                    }),
                );
            }
        }));
    }
    for handle in handles {
        handle.join().map_err(|_| "生产线程应正常结束")?;
    }

    wait_until(
        || {
            let guard = match executed.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            (0..KEYS).all(|index| {
                guard
                    .get(&format!("key-{index}"))
                    .map(Vec::len)
                    .unwrap_or_default()
                    == PER_KEY
            })
        },
        "所有任务执行完成",
    )?;

    let guard = match executed.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    for (key, order) in guard.iter() {
        let expected: Vec<usize> = (0..PER_KEY).collect();
        assert_eq!(*order, expected, "{key} 执行顺序错乱");
    }
    Ok(())
}

#[test]
fn slow_key_does_not_block_other_keys() -> TResult {
    let dispatcher = Arc::new(FrameDispatcher::new());
    let release = Arc::new(Mutex::new(false));
    let completed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // 第一个 slow-key 任务阻塞等待释放。
    let release_for_slow = Arc::clone(&release);
    dispatcher.dispatch(
        "slow-key",
        Box::new(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*lock(&release_for_slow) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }),
    );
    wait_until(|| dispatcher.pending("slow-key") <= 1, "首任务开始")?;

    let second = Arc::clone(&completed);
    dispatcher.dispatch(
        "slow-key",
        Box::new(move || {
            lock(&second).push("slow-second".to_owned());
        }),
    );
    let other = Arc::clone(&completed);
    dispatcher.dispatch(
        "other-key",
        Box::new(move || {
            lock(&other).push("other-key".to_owned());
        }),
    );
    let unkeyed = Arc::clone(&completed);
    dispatcher.dispatch(
        "",
        Box::new(move || {
            lock(&unkeyed).push("unkeyed".to_owned());
        }),
    );

    wait_until(
        || {
            let guard = lock(&completed);
            guard.iter().any(|value| value == "other-key")
                && guard.iter().any(|value| value == "unkeyed")
        },
        "其它键完成",
    )?;
    // 第二个 slow-key 任务必须仍排在阻塞任务之后。
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !lock(&completed).iter().any(|value| value == "slow-second"),
        "slow-key 的第二个任务抢跑了"
    );

    *lock(&release) = true;
    wait_until(
        || lock(&completed).iter().any(|value| value == "slow-second"),
        "slow-key 释放后完成",
    )?;
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn frame(body: FrameBody) -> Frame {
    Frame {
        body: Some(body),
        ..Default::default()
    }
}

#[test]
fn order_keys_classify_session_scoped_frames() {
    let session_frames = [
        frame(FrameBody::Input(InputRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::Keys(KeysRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::Subscribe(SubscribeRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::SetSessionConfig(SetSessionConfigRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::CompactSession(CompactSessionRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::PtyWrite(PtyWriteRequest {
            session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
        frame(FrameBody::HandoverSession(HandoverSessionRequest {
            source_session_id: "sid-1".to_owned(),
            ..Default::default()
        })),
    ];
    for request in session_frames {
        assert_eq!(frame_order_key(&request), "sess\u{0}sid-1");
    }

    // 紧急控制帧不排序。
    assert_eq!(
        frame_order_key(&frame(FrameBody::StopSession(StopSessionRequest {
            session_id: "sid-1".to_owned(),
        }))),
        ""
    );
}

#[test]
fn order_keys_for_agent_defaults_start_and_upload() {
    assert_eq!(
        frame_order_key(&frame(FrameBody::SetAgentDefault(SetAgentDefaultRequest {
            tool: " pi ".to_owned(),
            ..Default::default()
        }))),
        "agent-default\u{0}pi"
    );
    assert_eq!(
        frame_order_key(&frame(FrameBody::StartSession(StartSessionRequest {
            tool: "codex".to_owned(),
            cwd: "/repo".to_owned(),
            resume_conversation_id: "conv-1".to_owned(),
            ..Default::default()
        }))),
        "start\u{0}codex\u{0}/repo\u{0}conv-1"
    );
    assert_eq!(
        frame_order_key(&frame(FrameBody::UploadMedia(UploadMediaRequest {
            upload_id: " up-1 ".to_owned(),
            ..Default::default()
        }))),
        "upload\u{0}up-1"
    );
    // 没有 body 的帧不需要排序。
    assert_eq!(frame_order_key(&Frame::default()), "");
}
