//! 配对连接独占屏幕预览。子进程经标准流交换 SDP 和屏幕序号，不开放新的监听服务。
use crate::frames::{DesktopPreviewRequest as Request, DesktopPreviewResponse as Reply};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::Duration;

const MAX_SDP: usize = 32 * 1024;
const EXPIRED: &str = "预览已结束，请重新打开";
type Result<T> = std::result::Result<T, &'static str>;

struct Lease(Arc<AtomicBool>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct Capture {
    token: String,
    heartbeat: mpsc::SyncSender<()>,
    answer: mpsc::SyncSender<String>,
    done: Arc<AtomicBool>,
    updates: mpsc::Receiver<Result<Reply>>,
    current: Reply,
}

#[derive(Default)]
pub(super) struct Preview(Option<Capture>, Option<PathBuf>);

impl Preview {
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

    pub(super) fn request(&mut self, req: &Request, busy: &Arc<AtomicBool>) -> Result<Reply> {
        if req.token.is_empty()
            || req.token.len() > 64
            || (req.choose_again && !matches!(req.action.as_str(), "start" | "interact"))
            || (req.source_index != 0 && req.action != "poll")
            || (req.video_profile != 0
                && (req.action != "poll" || req.source_index != 0 || req.video_profile > 4))
            || req.answer.len() > MAX_SDP
            || (req.action != "answer" && !req.answer.is_empty())
        {
            return Err("无效的预览参数");
        }
        if matches!(req.action.as_str(), "start" | "interact") {
            if !cfg!(all(target_os = "linux", feature = "desktop-preview")) {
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
                    if req.action == "interact" {
                        path.with_extension("interact.token")
                    } else {
                        path.clone()
                    }
                });
                self.0 = Some(Capture::launch(req, grant.as_deref(), busy)?);
            }
        }
        let c = self
            .0
            .as_mut()
            .filter(|c| c.token == req.token)
            .ok_or(EXPIRED)?;
        match req.action.as_str() {
            "stop" | "forget" => {
                if req.action == "forget" {
                    if c.current.state != "live" {
                        return Err(EXPIRED);
                    }
                    self.forget()?;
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
            "start" | "interact" | "poll" => {}
            "answer" if c.current.state == "offer" && req.answer.starts_with("v=0") => {
                c.answer.try_send(req.answer.clone()).map_err(|_| EXPIRED)?;
                c.current = Reply {
                    state: "connecting".into(),
                    ..Default::default()
                };
            }
            _ => return Err("无效的预览操作"),
        }
        let mut result = c.poll();
        if let Ok(reply) = &mut result
            && reply.state == "live"
            && !reply.remembered
            && let Some(path) = &self.1
        {
            reply.remembered = path.is_file() || path.with_extension("interact.token").is_file();
        }
        if result.is_err() {
            self.0 = None;
        }
        result
    }
}

impl Capture {
    fn launch(req: &Request, grant: Option<&Path>, busy: &Arc<AtomicBool>) -> Result<Self> {
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "已有屏幕预览，请稍后重试")?;
        let lease = Lease(Arc::clone(busy));
        let mut command = Command::new(std::env::current_exe().map_err(|_| EXPIRED)?);
        command.env_remove("SIDEKICK_PORTAL_GRANT");
        if let Some(path) = grant {
            command.env("SIDEKICK_PORTAL_GRANT", path);
        }
        let mut child = command
            .arg("desktop-preview-worker")
            .args(req.h264.then_some("--h264"))
            .args((req.action == "interact").then_some("--pointer"))
            .args(req.choose_again.then_some("--choose-again"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "无法启动屏幕预览")?;
        let (send, updates) = mpsc::sync_channel(4);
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
        std::thread::spawn(move || {
            // 最多等待授权、offer、连接和结束四条通知，禁止无界读取。
            let mut lines = BufReader::new(output.take(2 * MAX_SDP as u64 + 512)).lines();
            for line in lines.by_ref().take(4).map_while(std::result::Result::ok) {
                let update = parse_update(&line);
                let failed = update.is_err();
                if send.try_send(update).is_err() || failed {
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
        });
        Ok(Self {
            token: req.token.clone(),
            heartbeat,
            answer,
            done,
            updates,
            current: Reply {
                state: "waiting".into(),
                ..Default::default()
            },
        })
    }

    fn poll(&mut self) -> Result<Reply> {
        while let Ok(update) = self.updates.try_recv() {
            self.current = update?;
        }
        if matches!(
            self.heartbeat.try_send(()),
            Err(mpsc::TrySendError::Disconnected(()))
        ) {
            return Err(EXPIRED);
        }
        Ok(self.current.clone())
    }
}

fn parse_update(line: &str) -> Result<Reply> {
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

    #[test]
    fn preview_answer_is_single_use_and_stop_releases_owner() -> Result<()> {
        let (heartbeat, beats) = mpsc::sync_channel(1);
        let (answer, input) = mpsc::sync_channel(1);
        let (tx, updates) = mpsc::sync_channel(4);
        let mut preview = Preview(
            Some(Capture {
                token: "owner".into(),
                heartbeat,
                answer,
                updates,
                done: Arc::default(),
                current: Reply {
                    state: "waiting".into(),
                    ..Default::default()
                },
            }),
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
        tx.send(parse_update(r#""v=0""#)).map_err(|_| EXPIRED)?;
        assert_eq!(preview.request(&req, &busy)?.state, "offer");
        req.action = "answer".into();
        req.answer = "v=0".into();
        assert_eq!(preview.request(&req, &busy)?.state, "connecting");
        assert_eq!(input.try_recv().map_err(|_| EXPIRED)?, "v=0");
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
