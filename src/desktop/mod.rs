//! 投屏工作进程。先取得授权、预热管线，再开始唯一一次 WebRTC 协商。
mod capture;
mod encoder;
mod stream;
mod transport;
use gst::prelude::*;
use std::{
    error::Error,
    io::{self, BufRead, Read, Write},
    sync::mpsc,
    time::Duration,
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;
pub(super) fn status() -> Result<()> {
    capture::status()
}

struct Pipeline(gst::Pipeline);
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn send(value: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    Ok(out.flush()?)
}

// 测试入口只使用固定合成画面，路径与桌面授权互斥。
fn test_source() -> &'static str {
    match std::env::var("SIDEKICK_TEST_SCENE").as_deref() {
        Ok("still") => {
            "videotestsrc is-live=true pattern=smpte75 ! video/x-raw,format=BGRx,width=2560,height=1440,framerate=30/1"
        }
        Ok("settle") if cfg!(debug_assertions) => {
            "videotestsrc name=settle is-live=true pattern=smpte ! video/x-raw,format=BGRx,width=2560,height=1440,framerate=30/1"
        }
        Ok("motion") => {
            "videotestsrc is-live=true pattern=smpte ! video/x-raw,format=BGRx,width=2560,height=1440,framerate=30/1"
        }
        _ => {
            "videotestsrc is-live=true ! video/x-raw,format=BGRx,width=1280,height=720,framerate=30/1"
        }
    }
}

pub(super) fn run(pattern: bool, h264: bool) -> Result<()> {
    // 父进程持有唯一写端。即使 Bridge 异常退出，EOF 也会立即撤销授权。
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut line = String::new();
        if input.by_ref().take(65537).read_line(&mut line).is_ok()
            && let Ok(answer) = serde_json::from_str::<String>(&line)
            && answer.len() <= 32768
            && tx.send(answer).is_ok()
        {
            let mut cmd = [0];
            while input.read_exact(&mut cmd).is_ok() {
                let value = match cmd[0] {
                    b'1'..=b'4' | b'A'..=b'D' => char::from(cmd[0]).to_string(),
                    b'!' => {
                        let mut ice = String::new();
                        if input.by_ref().take(1026).read_line(&mut ice).is_err()
                            || !ice.ends_with('\n')
                            || !ice.starts_with("candidate:")
                        {
                            break;
                        }
                        ice.pop();
                        ice
                    }
                    _ => break,
                };
                if tx.send(value).is_err() {
                    break;
                }
            }
        }
        drop(tx);
        // 先让主循环关闭媒体管线。授权等待或显卡驱动退出钩子阻塞时只终止本工作进程。
        std::thread::sleep(Duration::from_secs(1));
        let _ =
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    });
    if gst::init().is_err()
        || [
            "webrtcbin",
            "nicesrc",
            "nicesink",
            "pipewiresrc",
            "dtlssrtpenc",
            "srtpenc",
            "videorate",
            "videoconvert",
            "videoscale",
        ]
        .iter()
        .any(|name| gst::ElementFactory::find(name).is_none())
    {
        return send("missing");
    }
    // 选择来源和显卡冷启动互不依赖。探测线程只处理合成图，不读取 Portal。
    // 主线程保留 GLib 主上下文，媒体管线只在两者完成后创建。
    let software = ["vp8enc", "rtpvp8pay"]
        .iter()
        .all(|name| gst::ElementFactory::find(name).is_some());
    if !software && !h264 {
        return send("missing");
    }
    let control = std::env::args().any(|s| s == "--pointer");
    if !pattern && capture::desktop_locked() {
        return send("locked");
    }
    let (selection, (path, gpu)) = std::thread::scope(|scope| {
        let probe = h264.then(|| scope.spawn(encoder::hardware_path));
        let selection = if pattern {
            Ok(None)
        } else {
            capture::screen(control).map(Some)
        };
        (
            selection,
            probe.and_then(|job| job.join().ok()).unwrap_or_default(),
        )
    });
    let mut capture = match selection {
        Ok(value) => value,
        Err(_) if !pattern && capture::desktop_locked() => return send("locked"),
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
                && std::env::args().any(|s| s == "--resume") =>
        {
            return send("no-grant");
        }
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied) =>
        {
            return send("denied");
        }
        Err(_) => return send("portal"),
    };
    if path == encoder::VideoPath::Vp8 && !software {
        return send("missing");
    }
    let remembered = capture.as_ref().is_some_and(|s| s.remembered);
    let prepared = encoder::prepare(path, software, |candidate| -> Result<_> {
        let sources = if let Some(selected) = capture.as_mut() {
            selected.sources()?
        } else if cfg!(debug_assertions) && std::env::var_os("SIDEKICK_TEST_MULTI").is_some() {
            let portrait = "videotestsrc is-live=true pattern=ball ! video/x-raw,format=BGRx,width=720,height=1280,framerate=30/1";
            vec![test_source().to_owned(), portrait.to_owned()]
        } else {
            vec![test_source().to_owned()]
        };
        stream::warm(&sources, candidate, pattern)
    });
    let Ok((path, ready)) = prepared else {
        return send("failed");
    };
    let pointer = if pattern && control {
        Some(capture::Input::pattern())
    } else {
        capture.as_mut().and_then(capture::Screen::take_input)
    };
    if std::env::args().any(|arg| arg == "--trickle") {
        send(&format!("path {}:{}", gpu.name(), path.name()))?;
    }
    if stream::connect(ready, remembered, pointer, rx, pattern).is_err() {
        send("failed")?;
    }
    Ok(())
}
