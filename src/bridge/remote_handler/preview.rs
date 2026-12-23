//! 2026-12-22 成功连接与正常结束后刷新编码路径有效期。
//! 配对连接独占屏幕预览。子进程经标准流交换 SDP 和屏幕序号，不开放新的监听服务。
use crate::frames::{DesktopPreviewRequest as Request, DesktopPreviewResponse as Reply};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

// 只在当前进程中缓存一个实际连通的编码路径，不保存桌面、设备或网络信息。
static VIDEO_PATH: Mutex<Option<(Instant, String)>> = Mutex::new(None);
const MAX_ICE: usize = 32;

fn valid_ice(candidate: &str) -> bool {
    candidate.starts_with("candidate:")
        && candidate.len() <= 1024
        && candidate.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

fn cached_path(entry: Option<&(Instant, String)>, now: Instant) -> Option<&str> {
    entry
        .filter(|(time, _)| now.saturating_duration_since(*time) < Duration::from_secs(300))
        .map(|(_, path)| path.as_str())
}

const MAX_SDP: usize = 32 * 1024;
const EXPIRED: &str = "预览已结束，请重新打开";
type Result<T> = std::result::Result<T, &'static str>;

struct Lease(Arc<AtomicBool>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 只在已确认连通、使用硬编协商且正常停止时刷新，避免长会话结束后重新探测。
fn refresh_on_stop(entry: &mut Option<(Instant, String)>, live_h264: bool, now: Instant) {
    if live_h264 && let Some((verified, _)) = entry {
        *verified = now;
    }
}

struct Capture {
    requested_h264: bool,
    token: String,
    heartbeat: mpsc::SyncSender<()>,
    answer: mpsc::SyncSender<String>,
    done: Arc<AtomicBool>,
    updates: mpsc::Receiver<Result<Reply>>,
    changed: Arc<AtomicBool>,
    received_ice: usize,
    current: Reply,
}

#[derive(Default)]
pub(super) struct Preview(
    Option<Capture>,
    Option<PathBuf>,
    pub(super) Option<Arc<Notify>>,
);

impl Preview {
    pub(super) fn changed(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|c| c.changed.load(Ordering::Acquire) || c.done.load(Ordering::Acquire))
    }

    pub(super) fn bind(&mut self, path: &Path, id: &str, pin: &[u8]) {
        use sha2::{Digest, Sha256};
        let hash = Sha256::new()
            .chain_update(id.as_bytes())
            .chain_update(pin)
            .finalize();
        self.1 = Some(path.with_file_name(format!(
            "preview-{}.token",
            crate::bridge::media::entry_sha_id(&hash)
        )));
    }

    fn forget(&self) -> Result<()> {
        if let Some(path) = &self.1 {
            for file in [
                path.clone(),
                path.with_extension("interact.token"),
                path.with_extension("control.token"),
            ] {
                if let Err(err) = std::fs::remove_file(file)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    return Err("无法清除电脑上的共享记录");
                }
            }
        }
        Ok(())
    }

    /// 处理同一令牌的预览命令，只有正常停止才延长最近成功路径的有效期。
    pub(super) fn request(&mut self, req: &Request, busy: &Arc<AtomicBool>) -> Result<Reply> {
        if req.token.is_empty()
            || req.token.len() > 64
            || (req.choose_again && !matches!(req.action.as_str(), "start" | "interact"))
            || (req.source_index != 0 && req.action != "poll")
            || (req.video_profile != 0
                && (req.action != "poll" || req.source_index != 0 || req.video_profile > 4))
            || req.ice.len() > MAX_ICE
            || (!req.ice.is_empty()
                && (!matches!(req.action.as_str(), "answer" | "poll")
                    || req.ice.iter().any(|v| !valid_ice(v))))
            || req.answer.len() > MAX_SDP
            || (req.action != "answer" && !req.answer.is_empty())
        {
            return Err("无效的预览参数");
        }
        let resume = matches!(req.action.as_str(), "resume" | "resume_interact");
        if resume || matches!(req.action.as_str(), "start" | "interact") {
            if !crate::platform::DESKTOP_PREVIEW {
                return Err("请使用支持屏幕预览的 Linux Bridge");
            }
            if self
                .0
                .as_ref()
                .is_some_and(|c| c.token != req.token && c.done.load(Ordering::Acquire))
            {
                self.0 = None;
            }
            if self.0.is_none() {
                // 上一个工作进程异步收尾，客户端可短暂重试，不能在路由线程上等待。
                if busy.load(Ordering::Acquire) {
                    return Ok(Reply {
                        state: "busy".into(),
                        ..Default::default()
                    });
                }
                if req.choose_again {
                    self.forget()?;
                }
                let grant = self.1.as_ref().map(|path| {
                    if matches!(req.action.as_str(), "interact" | "resume_interact") {
                        path.with_extension("interact.token")
                    } else {
                        path.clone()
                    }
                });
                if resume && !grant.as_deref().is_some_and(Path::is_file) {
                    return Err("没有可恢复的共享授权");
                }
                self.0 = Some(Capture::launch(
                    req,
                    grant.as_deref(),
                    busy,
                    self.2.clone(),
                )?);
            }
        }
        let c = self
            .0
            .as_mut()
            .filter(|c| c.token == req.token)
            .ok_or(EXPIRED)?;
        if c.received_ice + req.ice.len() > MAX_ICE
            || (!req.ice.is_empty()
                && req.action == "poll"
                && !matches!(c.current.state.as_str(), "connecting" | "live"))
        {
            return Err("无效的网络候选");
        }
        match req.action.as_str() {
            "stop" | "forget" => {
                if req.action == "forget" {
                    if c.current.state != "live" {
                        return Err(EXPIRED);
                    }
                    self.forget()?;
                } else if let Ok(mut entry) = VIDEO_PATH.lock() {
                    refresh_on_stop(
                        &mut entry,
                        c.requested_h264
                            && c.current.state == "live"
                            && !c.done.load(Ordering::Acquire),
                        Instant::now(),
                    );
                }
                self.0 = None;
                return Ok(Reply {
                    state: "stopped".into(),
                    ..Default::default()
                });
            }
            "poll" if req.video_profile != 0 && c.current.state == "live" => {
                let command = match req.video_profile {
                    1 => "A",
                    2 => "B",
                    3 => "C",
                    4 => "D",
                    _ => return Err(EXPIRED),
                };
                c.answer.try_send(command.into()).map_err(|_| EXPIRED)?;
            }
            "poll" if req.video_profile != 0 => return Err(EXPIRED),
            "poll" if req.source_index != 0 => {
                if c.current.state != "live" || req.source_index > c.current.source_count {
                    return Err("屏幕不可用");
                }
                c.answer
                    .try_send(req.source_index.to_string())
                    .map_err(|_| EXPIRED)?;
            }
            "start" | "interact" | "resume" | "resume_interact" | "poll" | "wait" => {}
            "answer" if c.current.state == "offer" && req.answer.starts_with("v=0") => {
                c.answer.try_send(req.answer.clone()).map_err(|_| EXPIRED)?;
                c.current = Reply {
                    state: "connecting".into(),
                    ..Default::default()
                };
            }
            _ => return Err("无效的预览操作"),
        }
        if !req.ice.is_empty() {
            let mut batch = String::new();
            for candidate in &req.ice {
                batch.push('!');
                batch.push_str(candidate);
                batch.push('\n');
            }
            c.answer.try_send(batch).map_err(|_| EXPIRED)?;
            c.received_ice += req.ice.len();
        }
        let result = c.poll();
        if result.is_err() || result.as_ref().is_ok_and(|r| r.state == "interrupted") {
            self.0 = None;
        }
        result
    }
}

impl Capture {
    /// 记录协商模式，成功进入直播即更新缓存时间。
    fn launch(
        req: &Request,
        grant: Option<&Path>,
        busy: &Arc<AtomicBool>,
        wake: Option<Arc<Notify>>,
    ) -> Result<Self> {
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "已有屏幕预览，请稍后重试")?;
        let lease = Lease(Arc::clone(busy));
        let mut command = Command::new(std::env::current_exe().map_err(|_| EXPIRED)?);
        command
            .env_remove("SIDEKICK_PORTAL_GRANT")
            .env_remove("SIDEKICK_VIDEO_PATH")
            .env_remove("SIDEKICK_VIDEO_CACHE");
        if req.h264
            && let Ok(cache) = VIDEO_PATH.lock()
            && let Some(path) = cached_path(cache.as_ref(), Instant::now())
        {
            command.env("SIDEKICK_VIDEO_CACHE", path);
        }
        if let Some(path) = grant {
            command.env("SIDEKICK_PORTAL_GRANT", path);
        }
        let mut child = command
            .arg("desktop-preview-worker")
            .arg("--trickle")
            .args(req.h264.then_some("--h264"))
            .args(
                (matches!(req.action.as_str(), "interact" | "resume_interact"))
                    .then_some("--pointer"),
            )
            .args(matches!(req.action.as_str(), "resume" | "resume_interact").then_some("--resume"))
            .args(req.choose_again.then_some("--choose-again"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "无法启动屏幕预览")?;
        let (send, updates) = mpsc::sync_channel(MAX_ICE + 5);
        let (answer, rx) = mpsc::sync_channel::<String>(4);
        let (heartbeat, beats) = mpsc::sync_channel(1);
        let Some((mut input, output)) = child.stdin.take().zip(child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EXPIRED);
        };
        std::thread::spawn(move || {
            if let Ok(sdp) = rx.recv_timeout(Duration::from_secs(100))
                && serde_json::to_writer(&mut input, &sdp).is_ok()
                && input.write_all(b"\n").is_ok()
            {
                // 保留管道写端直到连接被释放，子进程用 EOF 监测父进程退出。
                while let Ok(index) = rx.recv() {
                    if input.write_all(index.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        let changed = Arc::new(AtomicBool::new(false));
        let dirty = changed.clone();
        let notify = wake.clone();
        let h264 = req.h264;
        std::thread::spawn(move || {
            let mut lines = BufReader::new(output.take(2 * MAX_SDP as u64 + 35_000)).lines();
            let mut path = None;
            for line in lines
                .by_ref()
                .take(MAX_ICE + 6)
                .map_while(std::result::Result::ok)
            {
                if let Some(value) = line.strip_prefix("path ") {
                    path = match value.split_once(':') {
                        Some((
                            "amd" | "intel" | "nvidia" | "unknown",
                            "cuda" | "nvenc" | "va" | "valp" | "va-system" | "vp8",
                        )) => Some(value.to_owned()),
                        _ => None,
                    };
                    continue;
                }
                if h264 && let Ok(mut cache) = VIDEO_PATH.lock() {
                    if line.starts_with("live ") {
                        if let Some(value) = path.take() {
                            *cache = Some((Instant::now(), value));
                        }
                    } else if line == "failed" {
                        *cache = None;
                    }
                }
                let update = parse_update(&line);
                let failed = update.is_err();
                if send.try_send(update).is_err() {
                    break;
                }
                dirty.store(true, Ordering::Release);
                if let Some(w) = &notify {
                    w.notify_one();
                }
                if failed {
                    break;
                }
            }
        });
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        std::thread::spawn(move || {
            loop {
                if beats.recv_timeout(Duration::from_secs(12)).is_err()
                    || !matches!(child.try_wait(), Ok(None))
                {
                    break;
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            drop(lease);
            finished.store(true, Ordering::Release);
            if let Some(w) = wake {
                w.notify_one();
            }
        });
        Ok(Self {
            requested_h264: h264,
            token: req.token.clone(),
            heartbeat,
            answer,
            done,
            updates,
            changed,
            received_ice: 0,
            current: Reply {
                state: "waiting".into(),
                ..Default::default()
            },
        })
    }

    fn poll(&mut self) -> Result<Reply> {
        self.changed.store(false, Ordering::Release);
        let mut ice = std::mem::take(&mut self.current.ice);
        while let Ok(update) = self.updates.try_recv() {
            let mut reply = update?;
            if reply.state == "ice" {
                ice.append(&mut reply.ice);
            } else {
                self.current = reply;
            }
        }
        if ice.len() > MAX_ICE {
            return Err(EXPIRED);
        }
        if self.current.state == "waiting" {
            self.current.ice = std::mem::take(&mut ice);
        }
        if matches!(
            self.heartbeat.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        ) {
            return Err(EXPIRED);
        }
        let mut reply = self.current.clone();
        reply.ice = ice;
        Ok(reply)
    }
}

fn parse_update(line: &str) -> Result<Reply> {
    if let Some(value) = line.strip_prefix("ice ") {
        if !valid_ice(value) {
            return Err(EXPIRED);
        }
        return Ok(Reply {
            state: "ice".into(),
            ice: vec![value.into()],
            ..Default::default()
        });
    }
    // 保持等待状态直至 offer 就绪，已授权来源数让手机区分授权和采集启动。
    if let Some(count) = line.strip_prefix("preparing ") {
        return Ok(Reply {
            state: "waiting".into(),
            source_count: count
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=4).contains(n))
                .ok_or(EXPIRED)?,
            ..Default::default()
        });
    }
    match line {
        _ if line.starts_with("live ") => {
            let (count, remembered) = line[5..].split_once(' ').ok_or(EXPIRED)?;
            Ok(Reply {
                state: "live".into(),
                source_count: count
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=4).contains(n))
                    .ok_or(EXPIRED)?,
                remembered: remembered.parse().map_err(|_| EXPIRED)?,
                ..Default::default()
            })
        }
        "interrupted" => Ok(Reply {
            state: "interrupted".into(),
            ..Default::default()
        }),
        "no-grant" => Err("没有可恢复的共享授权"),
        "locked" => Err("电脑已锁屏，请解锁后重新连接"),
        "denied" => Err("电脑端已取消共享"),
        "missing" => Err("电脑端缺少 GStreamer 组件，请检查 libnice、WebRTC 和 VP8 编码器"),
        "portal" => Err("电脑端无法共享屏幕，请检查图形会话与 PipeWire"),
        "failed" => Err("无法建立视频连接，请检查编码器及局域网或 VPN"),
        _ => {
            let offer: String = serde_json::from_str(line).map_err(|_| EXPIRED)?;
            if offer.len() > MAX_SDP || !offer.starts_with("v=0") {
                return Err(EXPIRED);
            }
            Ok(Reply {
                state: "offer".into(),
                offer,
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(target_os = "linux", feature = "desktop-preview"))]
    #[test]
    fn control_cannot_reuse_screen_grant_or_compete_for_an_active_worker() -> Result<()> {
        let mut preview = Preview::default();
        let busy = Arc::new(AtomicBool::new(true));
        let mut req = Request {
            token: "test".into(),
            action: "interact".into(),
            ..Default::default()
        };
        assert_eq!(preview.request(&req, &busy)?.state, "busy");
        req.video_profile = 2;
        assert!(preview.request(&req, &busy).is_err());
        assert!(preview.0.is_none());
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "desktop-preview"))]
    #[test]
    fn resume_requires_a_matching_saved_grant() {
        let mut preview = Preview::default();
        let busy = Arc::default();
        for action in ["resume", "resume_interact"] {
            let mut req = Request {
                token: "phone".into(),
                action: action.into(),
                ..Default::default()
            };
            assert_eq!(
                preview.request(&req, &busy).err(),
                Some("没有可恢复的共享授权")
            );
            req.choose_again = true;
            assert!(preview.request(&req, &busy).is_err());
        }
        assert!(!busy.load(Ordering::Acquire));
        assert!(parse_update("interrupted").is_ok_and(|reply| reply.state == "interrupted"));
        assert!(parse_update("no-grant").is_err());
    }

    #[test]
    fn locked_desktop_is_not_an_expired_share() {
        assert_eq!(
            parse_update("locked").err(),
            Some("电脑已锁屏，请解锁后重新连接")
        );
    }

    /// 短暂回连可复用长期运行的路径，启动取消和失败后不恢复过期值。
    #[test]
    fn live_stop_extends_only_existing_verified_paths() {
        let first = Instant::now();
        let end = first + Duration::from_secs(600);
        let mut entry = Some((first, String::from("intel:cuda")));
        refresh_on_stop(&mut entry, false, end);
        assert_eq!(cached_path(entry.as_ref(), end), None);
        refresh_on_stop(&mut entry, true, end);
        assert_eq!(cached_path(entry.as_ref(), end), Some("intel:cuda"));
        assert_eq!(
            cached_path(entry.as_ref(), end + Duration::from_secs(300)),
            None
        );
        entry = None;
        refresh_on_stop(&mut entry, true, end);
        assert!(entry.is_none());
    }

    #[test]
    fn preview_answer_is_single_use_and_stop_releases_owner() -> Result<()> {
        let (heartbeat, beats) = mpsc::sync_channel(1);
        let (answer, input) = mpsc::sync_channel(1);
        let (tx, updates) = mpsc::sync_channel(4);
        let mut preview = Preview(
            Some(Capture {
                requested_h264: false,
                token: "owner".into(),
                heartbeat,
                answer,
                updates,
                changed: Arc::default(),
                received_ice: 0,
                done: Arc::default(),
                current: Reply {
                    state: "waiting".into(),
                    ..Default::default()
                },
            }),
            None,
            None,
        );
        let busy = Arc::new(AtomicBool::new(true));
        let mut req = Request {
            token: "foreign".into(),
            action: "stop".into(),
            ..Default::default()
        };
        assert!(preview.request(&req, &busy).is_err());
        req.token = "owner".into();
        req.action = "poll".into();
        assert!(parse_update("preparing 0").is_err());
        assert!(parse_update("preparing 5").is_err());
        tx.send(parse_update("preparing 2")).map_err(|_| EXPIRED)?;
        let progress = preview.request(&req, &busy)?;
        assert_eq!(progress.state, "waiting");
        assert_eq!(progress.source_count, 2);
        tx.send(parse_update(
            "ice candidate:1 1 UDP 1 192.0.2.1 1234 typ host",
        ))
        .map_err(|_| EXPIRED)?;
        assert!(preview.request(&req, &busy)?.ice.is_empty());
        tx.send(parse_update(r#""v=0""#)).map_err(|_| EXPIRED)?;
        let offer = preview.request(&req, &busy)?;
        assert_eq!(offer.state, "offer");
        assert_eq!(offer.ice.len(), 1);
        assert!(preview.request(&req, &busy)?.ice.is_empty());
        req.action = "answer".into();
        req.answer = "v=0".into();
        assert_eq!(preview.request(&req, &busy)?.state, "connecting");
        assert_eq!(input.try_recv().map_err(|_| EXPIRED)?, "v=0");
        let mut wait = Request {
            token: req.token.clone(),
            action: "wait".into(),
            ..Default::default()
        };
        assert_eq!(preview.request(&wait, &busy)?.state, "connecting");
        wait.action = "poll".into();
        wait.ice = vec!["candidate:1 1 UDP 1 192.0.2.1 1234 typ host".into()];
        preview.request(&wait, &busy)?;
        assert_eq!(
            input.try_recv().map_err(|_| EXPIRED)?,
            format!("!{}\n", wait.ice[0])
        );
        wait.ice = vec!["candidate:2\nA".into()];
        assert!(preview.request(&wait, &busy).is_err());
        assert!(input.try_recv().is_err());
        assert!(preview.request(&req, &busy).is_err());
        req.answer.clear();
        tx.send(parse_update("live 2 true")).map_err(|_| EXPIRED)?;
        req.action = "poll".into();
        assert!(preview.request(&req, &busy)?.remembered);
        req.source_index = 3;
        assert!(preview.request(&req, &busy).is_err());
        req.source_index = 2;
        preview.request(&req, &busy)?;
        assert_eq!(input.try_recv().map_err(|_| EXPIRED)?, "2");
        req.video_profile = 3;
        assert!(preview.request(&req, &busy).is_err());
        req.source_index = 0;
        preview.request(&req, &busy)?;
        assert_eq!(input.try_recv().map_err(|_| EXPIRED)?, "C");
        req.video_profile = 5;
        assert!(preview.request(&req, &busy).is_err());
        req.video_profile = 0;
        req.action = "stop".into();
        assert_eq!(preview.request(&req, &busy)?.state, "stopped");
        assert_eq!(beats.into_iter().count(), 1);
        assert!(matches!(
            input.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        Ok(())
    }

    #[test]
    fn forgetting_authorization_clears_both_modes_only_for_this_device() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("preview-forget-{}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|_| "create")?;
        let mut a = Preview::default();
        let mut b = Preview::default();
        a.bind(&dir.join("peers"), "one", &[1; 32]);
        b.bind(&dir.join("peers"), "two", &[2; 32]);
        let view = a.1.as_ref().ok_or("view")?;
        let pointer = view.with_extension("interact.token");
        let other =
            b.1.as_ref()
                .ok_or("other")?
                .with_extension("interact.token");
        for file in [view, &pointer, &other] {
            std::fs::write(file, b"test").map_err(|_| "write")?;
        }
        #[cfg(all(target_os = "linux", feature = "desktop-preview"))]
        {
            let mut resume = Preview(None, Some(view.clone()), None);
            let busy = Arc::default();
            std::fs::remove_file(&pointer).map_err(|_| "remove")?;
            let req = Request {
                action: "resume_interact".into(),
                token: "phone".into(),
                ..Default::default()
            };
            assert_eq!(
                resume.request(&req, &busy).err(),
                Some("没有可恢复的共享授权")
            );
            assert!(view.exists() && !busy.load(Ordering::Acquire));
            std::fs::write(&pointer, b"test").map_err(|_| "write")?;
        }
        a.forget()?;
        assert!(!view.exists() && !pointer.exists());
        assert!(other.exists());
        b.forget()?;
        std::fs::remove_dir(dir).map_err(|_| "cleanup")
    }

    #[test]
    fn preview_grants_are_scoped_by_device_and_pin() -> Result<()> {
        let mut a = Preview::default();
        let mut b = Preview::default();
        let path = Path::new("devices.json");
        a.bind(path, "phone", &[1; 32]);
        b.bind(path, "tablet", &[1; 32]);
        assert_ne!(a.1, b.1);
        b.bind(path, "phone", &[2; 32]);
        assert_ne!(a.1, b.1);
        b.bind(path, "phone", &[1; 32]);
        assert_eq!(a.1, b.1);
        for update in ["live 0 false", "live 5 true", "live 2 arbitrary"] {
            assert!(parse_update(update).is_err());
        }
        assert_eq!(parse_update("live 4 true")?.source_count, 4);
        Ok(())
    }

    #[test]
    fn preview_rejects_stale_signals_and_bounds_offers() {
        let now = Instant::now();
        let entry = (now, String::from("amd:va"));
        assert_eq!(cached_path(Some(&entry), now), Some("amd:va"));
        assert_eq!(
            cached_path(Some(&entry), now + Duration::from_secs(300)),
            None
        );
        assert!(parse_update("ice candidate:1\nA").is_err());
        assert!(parse_update("ice invalid").is_err());
        let mut preview = Preview::default();
        let busy = Arc::default();
        for action in ["stop", "answer", "poll"] {
            let req = Request {
                token: "old".into(),
                action: action.into(),
                ..Default::default()
            };
            assert!(preview.request(&req, &busy).is_err());
        }
        assert!(parse_update("denied").is_err());
        assert!(parse_update(&format!(r#""v=0{}""#, "a".repeat(MAX_SDP))).is_err());
        assert!(parse_update(r#""v=0\r\n""#).is_ok_and(|r| r.state == "offer"));
    }
}
