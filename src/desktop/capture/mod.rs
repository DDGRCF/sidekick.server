//! Linux Portal 会话、屏幕权限和 PipeWire 连接。工作进程退出时释放授权资源。
use super::{Result, encoder, send};
use gio::{
    glib::{
        self, Variant,
        variant::{Handle, ObjectPath},
    },
    prelude::*,
};
use std::{
    collections::HashMap,
    io::{self, Read, Write},
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc,
    time::{Duration, Instant},
};
type Options = HashMap<String, Variant>;
const DEST: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";

const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
mod clipboard;
mod keyboard;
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

pub(super) struct Screen {
    bus: gio::DBusConnection,
    session: ObjectPath,
    nodes: Vec<u32>,
    _clipboard: Option<gio::SignalSubscription>,
    pointer: Option<pointer::Target>,
    fds: Vec<OwnedFd>,
    pub(super) remembered: bool,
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
pub(super) fn desktop_locked() -> bool {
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

pub(super) fn screen(control: bool) -> Result<Screen> {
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
    Ok(Screen {
        _clipboard: subscription,
        pointer: control
            .then(|| pointer::Target::Portal(bus.clone(), session.clone(), devices, clip)),
        bus,
        session,
        nodes: streams.into_iter().map(|(node, _)| node).collect(),
        fds: Vec::new(),
        remembered,
    })
}

/// 重试只重开本次授权的连接，不能复用上一次管线消费过的套接字。
impl Screen {
    pub(super) fn sources(&mut self) -> Result<Vec<String>> {
        self.fds.clear();
        let mut sources = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let fd = open_remote(&self.bus, &self.session)?;
            sources.push(format!(
                "pipewiresrc fd={} path={node} do-timestamp=true min-buffers=4 keepalive-time=1000",
                fd.as_raw_fd()
            ));
            self.fds.push(fd);
        }
        Ok(sources)
    }
    pub(super) fn take_input(&mut self) -> Option<Input> {
        self.pointer.take().map(Input)
    }
}

pub(super) struct Input(pointer::Target);
impl Input {
    pub(super) fn pattern() -> Self {
        Self(pointer::Target::Pattern)
    }
    pub(super) fn attach(self, rtc: &gst::Element) -> Result<gst_webrtc::WebRTCDataChannel> {
        self.0.attach(rtc)
    }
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

// 工作进程独占一条会话总线连接，进程退出时 Portal 自动释放请求。
// 不阻止注销、切换用户或手动锁屏，系统拒绝时继续播放。
pub(super) fn inhibit_stream() -> Option<gio::DBusConnection> {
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

#[cfg(test)]
mod tests {
    use super::*;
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
