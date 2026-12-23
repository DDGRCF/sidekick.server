//! 2026-12-22 以实际 RTP 格式为编码器预热完成条件。
//! Bridge 内置的屏幕预览子进程。每次由 Portal 验证当前设备的共享许可。
use gio::{
    glib::{
        self, Variant,
        variant::{Handle, ObjectPath},
    },
    prelude::*,
};
use gst::prelude::*;
use gst_webrtc::{
    WebRTCICEGatheringState as Ice, WebRTCPeerConnectionState as Peer,
    WebRTCSessionDescription as Description,
};
use std::{
    collections::HashMap,
    error::Error,
    io::{self, BufRead, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Options = HashMap<String, Variant>;
const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";

const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
#[path = "desktop_clipboard.rs"]
mod clipboard;
#[path = "desktop_keyboard.rs"]
mod keyboard;
#[path = "desktop_pointer.rs"]
mod pointer;

// GNOME 在同一 D-Bus 连接上按 handle_token 导出请求对象。
// 前一个请求已经返回时，后端仍可能保留它，不能复用默认路径 /t。
fn request_options() -> Options {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Options::from([("handle_token".into(), format!("sidekick_{id}").to_variant())])
}

fn request(
    bus: &gio::DBusConnection,
    interface: &str,
    method: &str,
    args: Variant,
) -> Result<Options> {
    let (tx, rx) = mpsc::sync_channel(4);
    let _subscription = bus.subscribe_to_signal(
        Some(DEST),
        Some("org.freedesktop.portal.Request"),
        Some("Response"),
        None,
        None,
        gio::DBusSignalFlags::NONE,
        move |signal| {
            let _ = tx.try_send((signal.object_path.to_owned(), signal.parameters.clone()));
        },
    );
    let reply = bus.call_sync(
        Some(DEST),
        PATH,
        interface,
        method,
        Some(&args),
        None,
        gio::DBusCallFlags::NONE,
        5000,
        gio::Cancellable::NONE,
    )?;
    let (handle,) = reply.get::<(ObjectPath,)>().ok_or("invalid request")?;
    let ctx = glib::MainContext::default();
    let deadline = Instant::now() + Duration::from_secs(75);
    while Instant::now() < deadline {
        ctx.iteration(false);
        if let Ok((path, response)) = rx.try_recv()
            && path == handle.as_str()
        {
            let (code, options) = response.get::<(u32, Options)>().ok_or("invalid response")?;
            return match code {
                0 => Ok(options),
                1 => Err(io::Error::from(io::ErrorKind::PermissionDenied).into()),
                _ => Err("portal failed".into()),
            };
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    Err("portal timeout".into())
}

struct Screen {
    _bus: gio::DBusConnection,
    _clipboard: Option<gio::SignalSubscription>,
    pointer: Option<pointer::Target>,
    sources: Vec<(OwnedFd, u32)>,
    remembered: bool,
}

fn selection(session: &ObjectPath, persist: bool, restore: Option<&str>) -> Variant {
    let mut opts = request_options();
    opts.extend([
        ("types".into(), 3u32.to_variant()),
        ("multiple".into(), true.to_variant()),
        ("cursor_mode".into(), 2u32.to_variant()),
    ]);
    if persist {
        opts.insert("persist_mode".into(), 2u32.to_variant());
        if let Some(token) = restore {
            opts.insert("restore_token".into(), token.to_variant());
        }
    }
    (session, opts).to_variant()
}

fn devices(session: &ObjectPath, persist: bool, restore: Option<&str>) -> Variant {
    let mut opts = request_options();
    opts.insert("types".into(), 3u32.to_variant());
    if persist {
        opts.insert("persist_mode".into(), 2u32.to_variant());
        if let Some(token) = restore {
            opts.insert("restore_token".into(), token.to_variant());
        }
    }
    (session, opts).to_variant()
}

fn persistent_portal(bus: &gio::DBusConnection, interface: &str) -> bool {
    bus.call_sync(
        Some(DEST),
        PATH,
        "org.freedesktop.DBus.Properties",
        "Get",
        Some(&(interface, "version").to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        3000,
        gio::Cancellable::NONE,
    )
    .ok()
    .and_then(|v| v.get::<(Variant,)>())
    .and_then(|(v,)| v.get::<u32>())
    .is_some_and(|version| version >= if interface == REMOTE { 2 } else { 4 })
}

// Portal 令牌只能用一次。先移除旧令牌，再由成功的 Start 响应补充下一枚。
fn take_grant(path: &std::path::Path, reset: bool) -> Result<Option<String>> {
    let mut text = String::new();
    if !reset && let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(4097).read_to_string(&mut text);
    }
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    Ok(
        (!text.is_empty() && text.len() <= 4096 && !text.contains(char::is_control))
            .then_some(text),
    )
}

fn store_grant(path: &std::path::Path, token: &str) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    if token.is_empty() || token.len() > 4096 || token.contains(char::is_control) {
        return false;
    }
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    else {
        return false;
    };
    if file.write_all(token.as_bytes()).is_err() {
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

// GNOME 锁屏时会禁止新建 RemoteDesktop。只读取状态，不唤醒显示器或启动服务。
// 非 GNOME 或查询不可用时仍交给 Portal 判断。
fn desktop_locked() -> bool {
    screensaver_active() == Some(true)
}

fn screensaver_active() -> Option<bool> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    bus.call_sync(
        Some("org.gnome.ScreenSaver"),
        "/org/gnome/ScreenSaver",
        "org.gnome.ScreenSaver",
        "GetActive",
        None,
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        750,
        gio::Cancellable::NONE,
    )
    .ok()
    .and_then(|v| v.get::<(bool,)>())
    .map(|(active,)| active)
}

fn output_state<'a>(states: impl IntoIterator<Item = &'a str>) -> &'static str {
    let mut off = false;
    let mut unknown = false;
    for state in states {
        match state.trim() {
            "On" => return "on",
            "Off" => off = true,
            _ => unknown = true,
        }
    }
    if off && !unknown { "off" } else { "unknown" }
}

// 只查询已连接的显示输出。没有 DPMS 属性时不能据此判定黑屏。
fn display_power() -> &'static str {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return "unknown";
    };
    let states = entries
        .flatten()
        .take(256)
        .filter_map(|entry| {
            let path = entry.path();
            let status = std::fs::read_to_string(path.join("status")).ok()?;
            (status.trim() == "connected")
                .then(|| std::fs::read_to_string(path.join("dpms")).unwrap_or_default())
        })
        .collect::<Vec<_>>();
    output_state(states.iter().map(String::as_str))
}

pub(super) fn status() -> Result<()> {
    let portal = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)
        .and_then(|bus| {
            bus.call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameHasOwner",
                Some(&(DEST,).to_variant()),
                None,
                gio::DBusCallFlags::NO_AUTO_START,
                750,
                gio::Cancellable::NONE,
            )
        })
        .ok()
        .and_then(|v| v.get::<(bool,)>())
        .map(|(active,)| active);
    let label = |value| match value {
        Some(true) => "active",
        Some(false) => "inactive",
        None => "unknown",
    };
    writeln!(
        io::stdout().lock(),
        "screensaver={} display_power={} portal={} display_gpu={}",
        label(screensaver_active()),
        display_power(),
        label(portal),
        encoder::display_gpu(std::path::Path::new("/sys/class/drm")).name()
    )?;
    Ok(())
}

fn screen(control: bool) -> Result<Screen> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?;
    let interface = if control { REMOTE } else { CAST };
    let grant = std::env::var_os("SIDEKICK_PORTAL_GRANT").map(std::path::PathBuf::from);
    let reset = std::env::args().any(|s| s == "--choose-again");
    let persist = grant.is_some() && persistent_portal(&bus, interface);
    let mut create = request_options();
    create.insert("session_handle_token".into(), "sidekick".to_variant());
    let created = request(&bus, interface, "CreateSession", (create,).to_variant())?;
    let session = ObjectPath::try_from(
        created
            .get("session_handle")
            .and_then(Variant::str)
            .ok_or("no session")?,
    )?;
    // 会话创建失败时保留上次授权，直到实际提交恢复令牌才消费。
    let restore = grant
        .as_deref()
        .filter(|_| persist)
        .map(|path| take_grant(path, reset))
        .transpose()?
        .flatten();
    if restore.is_none() && std::env::args().any(|s| s == "--resume") {
        return Err(io::Error::from(io::ErrorKind::NotFound).into());
    }
    if control {
        request(
            &bus,
            REMOTE,
            "SelectDevices",
            devices(&session, persist, restore.as_deref()),
        )?;
    }
    request(
        &bus,
        CAST,
        "SelectSources",
        selection(&session, persist && !control, restore.as_deref()),
    )?;
    let offered = control && clipboard::request(&bus, &session);
    let started = request(
        &bus,
        interface,
        "Start",
        (&session, "", request_options()).to_variant(),
    )?;
    // Start 已轮换单次授权。后续 PipeWire 打开失败也必须保留下一次恢复机会。
    let remembered = persist
        && grant
            .as_deref()
            .zip(started.get("restore_token").and_then(Variant::str))
            .is_some_and(|(path, token)| store_grant(path, token));
    let devices = started
        .get("devices")
        .and_then(Variant::get::<u32>)
        .unwrap_or(0)
        & 3;
    let clip = (offered
        && devices & 1 != 0
        && started
            .get("clipboard_enabled")
            .and_then(Variant::get::<bool>)
            == Some(true))
    .then(clipboard::Clipboard::default);
    let subscription = clip.as_ref().map(|c| c.subscribe(&bus, &session));
    let streams = started
        .get("streams")
        .and_then(Variant::get::<Vec<(u32, Options)>>)
        .ok_or("no streams")?;
    if !(1..=4).contains(&streams.len()) {
        return Err("select one to four sources".into());
    }
    if std::env::args().any(|arg| arg == "--trickle") {
        send(&format!("preparing {}", streams.len()))?;
    }
    let sources = streams
        .into_iter()
        .map(|(node, _)| open_remote(&bus, &session).map(|fd| (fd, node)))
        .collect::<Result<Vec<_>>>()?;
    Ok(Screen {
        _clipboard: subscription,
        pointer: control.then(|| pointer::Target::Portal(bus.clone(), session, devices, clip)),
        _bus: bus,
        sources,
        remembered,
    })
}

fn open_remote(bus: &gio::DBusConnection, session: &ObjectPath) -> Result<OwnedFd> {
    let (reply, fds) = bus.call_with_unix_fd_list_sync(
        Some(DEST),
        PATH,
        CAST,
        "OpenPipeWireRemote",
        Some(&(&session, Options::new()).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        5000,
        None::<&gio::UnixFDList>,
        gio::Cancellable::NONE,
    )?;
    let (index,) = reply.get::<(Handle,)>().ok_or("no index")?;
    let fd = fds.ok_or("no descriptors")?.get(index.0)?;
    Ok(fd)
}

struct Pipeline(gst::Pipeline);
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn describe(rtc: &gst::Element, action: &str, description: &Description) -> Result<()> {
    let promise = gst::Promise::new();
    rtc.emit_by_name::<()>(action, &[description, &promise]);
    if promise.wait() != gst::PromiseResult::Replied
        || promise.get_reply().is_some_and(|v| v.has_field("error"))
    {
        return Err("description rejected".into());
    }
    Ok(())
}

fn send(value: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    Ok(out.flush()?)
}

#[path = "desktop_encoder.rs"]
mod encoder;
#[path = "desktop_transport.rs"]
mod transport;

#[derive(Default)]
struct DisconnectGrace(Option<Instant>);

impl DisconnectGrace {
    fn expired(&mut self, state: Peer, now: Instant) -> bool {
        match state {
            Peer::Connected => self.0 = None,
            Peer::Disconnected => {
                self.0.get_or_insert(now);
            }
            Peer::Closed | Peer::Failed => return true,
            _ => {}
        }
        self.0
            .is_some_and(|since| now.duration_since(since) >= Duration::from_secs(8))
    }
}

// 工作进程独占一条会话总线连接，进程退出时 Portal 自动释放请求。
// 不阻止注销、切换用户或手动锁屏，系统拒绝时继续播放。
fn inhibit_stream() -> Option<gio::DBusConnection> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    let mut options = request_options();
    options.insert("reason".into(), "Sidekick 屏幕共享中".to_variant());
    bus.call_sync(
        Some(DEST),
        PATH,
        "org.freedesktop.portal.Inhibit",
        "Inhibit",
        Some(&("", 4_u32 | 8, options).to_variant()),
        None,
        gio::DBusCallFlags::NO_AUTO_START,
        500,
        gio::Cancellable::NONE,
    )
    .ok()?;
    Some(bus)
}

/// 启动采集并在获得 RTP 格式后暂停输入，直连完成再恢复。
fn stream(
    sources: &[String],
    remembered: bool,
    pointer: Option<pointer::Target>,
    answer: mpsc::Receiver<String>,
    path: encoder::VideoPath,
    pattern: bool,
) -> Result<()> {
    let hardware = path != encoder::VideoPath::Vp8;
    let processing = path.processing(sources.len() > 1);
    let codec = encoder::encoding(path);
    let trickle = std::env::args().any(|arg| arg == "--trickle");
    if pattern {
        eprintln!("test path {path:?}");
    }
    // 每条输入单独命名，启动和切换后暂停非活动来源。
    let (source, branches) = if sources.len() == 1 {
        (sources[0].clone(), String::new())
    } else {
        let inputs = sources
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let (factory, options) = source.split_once(' ').unwrap_or((source, ""));
                format!(
                    "{factory} name=display{i} {options}{} ! screens.sink_{i}",
                    path.source_import()
                )
            })
            .collect::<Vec<_>>()
            .join(" ");
        (
            "input-selector name=screens sync-streams=false cache-buffers=false".to_owned(),
            inputs,
        )
    };
    // 仅调试版的合成画面可以注入丢包，正常桌面路径没有额外媒体节点。
    let simulation =
        if cfg!(debug_assertions) && pattern && std::env::var_os("SIDEKICK_TEST_LOSS").is_some() {
            "identity name=loss !"
        } else {
            ""
        };
    // 只排队已缩放的帧，限制高分辨率输入的驻留。队列在编码器前，不能丢弃压缩参考帧。
    let pipeline = Pipeline(
        gst::parse::launch(&format!(
            "{source} \
             ! videorate name=gate drop-only=true ! {processing} \
             ! queue name=scaled max-size-buffers=1 leaky=downstream \
             ! {codec} ! {simulation} webrtcbin name=rtc bundle-policy=max-bundle {branches}"
        ))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "pipeline")?,
    );
    let mut transport = transport::Transport::attach(&pipeline.0, hardware)?;
    let selector = pipeline.0.by_name("screens");
    if let Some(switch) = &selector {
        switch.set_property("active-pad", switch.static_pad("sink_0").ok_or("source")?);
    }
    let displays = (0..sources.len())
        .filter_map(|i| pipeline.0.by_name(&format!("display{i}")))
        .collect::<Vec<_>>();
    // VA 变换后尺寸已是输出尺寸，必须从源 pad 读取当前屏幕的原始宽高。
    if let Some(first) = displays.first() {
        transport.select_source(first)?;
    }
    let mut active = 0;
    let rtc = pipeline.0.by_name("rtc").ok_or("rtc")?;
    // 只使用已有接口上的直连候选，禁止 libnice 在路由器创建 UPnP 映射。
    let ice = rtc.property::<glib::Object>("ice-agent");
    if ice.find_property("agent").is_some() {
        let agent = ice.property::<glib::Object>("agent");
        if agent.find_property("upnp").is_some() {
            agent.set_property("upnp", false);
        }
    }
    let bus = pipeline.0.bus().ok_or("bus")?;
    let transceiver = rtc
        .emit_by_name::<Option<gst_webrtc::WebRTCRTPTransceiver>>("get-transceiver", &[&0i32])
        .ok_or("transceiver")?;
    transceiver.set_property("do-nack", true);
    transceiver.set_direction(gst_webrtc::WebRTCRTPTransceiverDirection::Sendonly);
    let pad = rtc.static_pad("sink_0").ok_or("pad")?;
    // 协商需要 RTP caps，但首帧在授权和握手结束时已过期。只拦媒体，保留格式事件。
    let handshake = pad
        .add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            |_, _| gst::PadProbeReturn::Drop,
        )
        .ok_or("handshake probe")?;
    pipeline.0.set_state(gst::State::Playing)?;
    for display in displays.iter().skip(1) {
        let _ = display.set_state(gst::State::Paused);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while pad.current_caps().is_none() {
        if Instant::now() > deadline {
            return Err("source timeout".into());
        }
        tick(&bus, 8)?;
    }
    transport.format_ready()?;
    let channel = pointer.map(|target| target.attach(&rtc)).transpose()?;
    let promise = gst::Promise::new();
    rtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
    if promise.wait() != gst::PromiseResult::Replied {
        return Err("offer".into());
    }
    let offer = promise
        .get_reply()
        .ok_or("no offer")?
        .get::<Description>("offer")?;
    if trickle {
        let sent = std::sync::atomic::AtomicUsize::new(0);
        rtc.connect("on-ice-candidate", false, move |values| {
            if values.get(1)?.get::<u32>().ok()? == 0
                && let Ok(value) = values.get(2)?.get::<String>()
                && value.starts_with("candidate:")
                && value.len() <= 1024
                && !value.contains(char::is_control)
                && sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 32
            {
                let _ = send(&format!("ice {value}"));
            }
            None
        });
    }
    describe(&rtc, "set-local-description", &offer)?;
    let local = if trickle {
        offer
    } else {
        // 独立媒体冒烟工具没有候选回传通道。
        let deadline = Instant::now() + Duration::from_secs(5);
        while rtc.property::<Ice>("ice-gathering-state") != Ice::Complete
            && Instant::now() < deadline
        {
            tick(&bus, 8)?;
        }
        rtc.property::<Option<Description>>("local-description")
            .ok_or("no local")?
    };
    send(&serde_json::to_string(&local.sdp().as_text()?)?)?;
    let text = answer.recv_timeout(Duration::from_secs(20))?;
    let sdp = gst_sdp::SDPMessage::parse_buffer(text.as_bytes())?;
    if sdp.medias_len() != if channel.is_some() { 2 } else { 1 }
        || (channel.is_some() && sdp.media(1).and_then(|m| m.media()) != Some("application"))
        || sdp.media(0).and_then(|m| m.media()) != Some("video")
    {
        return Err("invalid media".into());
    }
    describe(
        &rtc,
        "set-remote-description",
        &Description::new(gst_webrtc::WebRTCSDPType::Answer, sdp),
    )?;
    let deadline = Instant::now() + Duration::from_secs(18);
    let mut handshake = Some(handshake);
    let mut grace = DisconnectGrace::default();
    let mut _inhibitor = None;
    let mut sample = Instant::now();
    let mut started = None;
    let mut switched = false;
    let loss = pipeline.0.by_name("loss");
    let mut settling = pipeline.0.by_name("settle");
    loop {
        // 优先唤醒切屏指令，空闲时维持原有的总线检查频率。
        let wait = if switched {
            66
        } else if started.is_some() {
            200
        } else {
            8
        };
        if channel.is_some() {
            glib::MainContext::default().iteration(false);
        }
        let command = answer.recv_timeout(Duration::from_millis(wait));
        tick(&bus, 0)?;
        if std::mem::take(&mut switched) {
            transport.fit();
        }
        match command {
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(command) if command.starts_with("candidate:") => {
                rtc.emit_by_name::<()>("add-ice-candidate", &[&0_u32, &command]);
            }
            Ok(command) if matches!(command.as_str(), "A" | "B" | "C" | "D") => {
                transport.profile(&command)?;
            }
            Ok(index) => {
                let index = index.parse::<usize>()?.checked_sub(1).ok_or("source")?;
                let switch = selector.as_ref().ok_or("selector")?;
                let pad = switch
                    .static_pad(&format!("sink_{index}"))
                    .ok_or("source")?;
                if index == active {
                    continue;
                }
                let next = displays.get(index).ok_or("source")?;
                next.set_state(gst::State::Playing)?;
                switch.set_property("active-pad", pad);
                if let Some(old) = displays.get(active) {
                    let _ = old.set_state(gst::State::Paused);
                }
                transport.select_source(next)?;
                active = index;
                // 先让新输入协商格式，再调整输出比例，避免硬编连续重配。
                switched = true;
                transport.connected()?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if started.is_some() {
            transport.feedback(&rtc);
        }
        if started.is_some() && sample.elapsed() >= Duration::from_secs(1) {
            sample = Instant::now();
            if started.is_some_and(|start: Instant| start.elapsed() >= Duration::from_secs(11))
                && let Some(source) = settling.take()
            {
                source.set_property_from_str("pattern", "smpte75");
            }
            if let (Some(element), Some(start)) = (&loss, started) {
                let seconds = sample.duration_since(start).as_secs();
                element.set_property(
                    "drop-probability",
                    if (3..8).contains(&seconds) {
                        0.10_f32
                    } else {
                        0.0_f32
                    },
                );
            }
            if let Some(rate) = transport.update()
                && pattern
            {
                eprintln!("test video target {rate} kbps");
            }
        }
        let state = rtc.property::<Peer>("connection-state");
        if started.is_some() && grace.expired(state, Instant::now()) {
            return send("interrupted");
        }
        match state {
            Peer::Connected => {
                let Some(probe) = handshake.take() else {
                    continue;
                };
                transport.fit();
                pad.remove_probe(probe);
                transport.connected()?;
                send(&format!("live {} {remembered}", sources.len()))?;
                if !pattern {
                    _inhibitor = inhibit_stream();
                }
                sample = Instant::now();
                started = Some(sample);
            }
            Peer::Closed | Peer::Failed => return Err("disconnected".into()),
            _ if started.is_none() && Instant::now() > deadline => return Err("timeout".into()),
            _ => {}
        }
    }
}

fn tick(bus: &gst::Bus, millis: u64) -> Result<()> {
    if bus
        .timed_pop_filtered(
            gst::ClockTime::from_mseconds(millis),
            &[gst::MessageType::Error, gst::MessageType::Eos],
        )
        .is_some()
    {
        return Err("media stopped".into());
    }
    Ok(())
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
    if !pattern && desktop_locked() {
        return send("locked");
    }
    let (selection, (path, gpu)) = std::thread::scope(|scope| {
        let probe = h264.then(|| scope.spawn(encoder::hardware_path));
        let selection = if pattern {
            Ok(None)
        } else {
            screen(control).map(Some)
        };
        (
            selection,
            probe.and_then(|job| job.join().ok()).unwrap_or_default(),
        )
    });
    let mut capture = match selection {
        Ok(value) => value,
        Err(_) if !pattern && desktop_locked() => return send("locked"),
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
    let sources = if let Some(selected) = capture.as_ref() {
        selected.sources.iter().map(|(fd, node)| format!(
            "pipewiresrc fd={} path={node} do-timestamp=true min-buffers=4 keepalive-time=1000", fd.as_raw_fd()
        )).collect::<Vec<_>>()
    } else if cfg!(debug_assertions) && std::env::var_os("SIDEKICK_TEST_MULTI").is_some() {
        vec![test_source().to_owned(), "videotestsrc is-live=true pattern=ball ! video/x-raw,format=BGRx,width=720,height=1280,framerate=30/1".to_owned()]
    } else {
        vec![test_source().to_owned()]
    };
    let pointer = if pattern && control {
        Some(pointer::Target::Pattern)
    } else {
        capture.as_mut().and_then(|s| s.pointer.take())
    };
    if std::env::args().any(|arg| arg == "--trickle") {
        send(&format!("path {}:{}", gpu.name(), path.name()))?;
    }
    if stream(&sources, remembered, pointer, rx, path, pattern).is_err() {
        send("failed")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_disconnect_grace_is_bounded_and_resets() {
        let now = Instant::now();
        let mut grace = DisconnectGrace::default();
        assert!(!grace.expired(Peer::Disconnected, now));
        assert!(!grace.expired(Peer::Connecting, now + Duration::from_secs(5)));
        assert!(grace.expired(Peer::Disconnected, now + Duration::from_secs(8)));
        assert!(!grace.expired(Peer::Connected, now + Duration::from_secs(9)));
        assert!(!grace.expired(Peer::Disconnected, now + Duration::from_secs(10)));
        assert!(grace.expired(Peer::Failed, now));
        assert!(grace.expired(Peer::Closed, now));
    }

    #[test]
    fn restore_tokens_are_private_consumed_once_and_resettable() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sidekick-grant-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("grant");
        assert!(store_grant(&path, "one"));
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        assert_eq!(take_grant(&path, false)?.as_deref(), Some("one"));
        assert_eq!(take_grant(&path, false)?, None);
        assert!(store_grant(&path, "two"));
        assert_eq!(take_grant(&path, true)?, None);
        assert!(!path.exists());
        std::fs::remove_dir(dir)?;
        Ok(())
    }

    #[test]
    fn source_selection_supports_multiple_and_respects_portal_capabilities() -> Result<()> {
        let path = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test")?;
        let (_, control) = devices(&path, true, Some("pointer"))
            .get::<(ObjectPath, Options)>()
            .ok_or("devices")?;
        assert_eq!(control.get("types").and_then(Variant::get::<u32>), Some(3));
        assert_eq!(
            control.get("restore_token").and_then(Variant::str),
            Some("pointer")
        );
        assert_eq!(
            control.get("persist_mode").and_then(Variant::get::<u32>),
            Some(2)
        );
        let request = selection(&path, false, Some("ignore"));
        assert_eq!(request.type_().as_str(), "(oa{sv})");
        let (session, options) = request
            .get::<(ObjectPath, Options)>()
            .ok_or("invalid selection")?;
        assert_eq!(session, path);
        let device_handle = control.get("handle_token").and_then(Variant::str);
        let source_handle = options.get("handle_token").and_then(Variant::str);
        assert!(device_handle.is_some() && source_handle.is_some());
        assert_ne!(device_handle, source_handle);
        assert_eq!(options.get("types").and_then(Variant::get::<u32>), Some(3));
        assert_eq!(
            options.get("cursor_mode").and_then(Variant::get::<u32>),
            Some(2)
        );
        assert_eq!(
            options.get("multiple").and_then(Variant::get::<bool>),
            Some(true)
        );
        let (_, persistent) = selection(&path, true, Some("test"))
            .get::<(ObjectPath, Options)>()
            .ok_or("invalid options")?;
        assert_eq!(
            persistent.get("persist_mode").and_then(Variant::get::<u32>),
            Some(2)
        );
        assert_eq!(
            persistent.get("restore_token").and_then(Variant::str),
            Some("test")
        );
        Ok(())
    }
}

#[cfg(test)]
mod desktop_status_tests {
    #[test]
    fn output_power_is_independent_of_lock() {
        use super::output_state;
        assert_eq!(output_state(["Off", "Off"]), "off");
        assert_eq!(output_state(["Off", "On"]), "on");
        assert_eq!(output_state(["Off", ""]), "unknown");
        assert_eq!(output_state([]), "unknown");
    }
}
