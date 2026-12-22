//! 仅向桌面提供用户主动粘贴的文本，不读取桌面剪贴板或记录正文。
use super::{DEST, Options, PATH, Result};
use gio::{
    glib::{
        Variant,
        variant::{Handle, ObjectPath},
    },
    prelude::*,
};
use std::{
    io::Write,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const IFACE: &str = "org.freedesktop.portal.Clipboard";
const FORMATS: [&str; 2] = ["text/plain;charset=utf-8", "text/plain"];
#[derive(Clone, Default)]
pub(super) struct Clipboard(Arc<Mutex<Option<(Instant, String)>>>);

fn call(bus: &gio::DBusConnection, method: &str, args: Variant) -> Result<()> {
    bus.call_sync(
        Some(DEST),
        PATH,
        IFACE,
        method,
        Some(&args),
        None,
        gio::DBusCallFlags::NONE,
        1000,
        gio::Cancellable::NONE,
    )?;
    Ok(())
}

pub(super) fn request(bus: &gio::DBusConnection, session: &ObjectPath) -> bool {
    call(
        bus,
        "RequestClipboard",
        (session, Options::new()).to_variant(),
    )
    .is_ok()
}

impl Clipboard {
    pub(super) fn offer(
        &self,
        bus: &gio::DBusConnection,
        session: &ObjectPath,
        text: &str,
    ) -> Result<()> {
        *self.0.lock().map_err(|_| "clipboard")? = Some((Instant::now(), text.to_owned()));
        let options = Options::from([("mime_types".into(), FORMATS.as_slice().to_variant())]);
        call(bus, "SetSelection", (session, options).to_variant())
    }

    pub(super) fn subscribe(
        &self,
        bus: &gio::DBusConnection,
        session: &ObjectPath,
    ) -> gio::SignalSubscription {
        let cache = self.clone();
        let owner = session.clone();
        let connection = bus.clone();
        bus.subscribe_to_signal(
            Some(DEST),
            Some(IFACE),
            Some("SelectionTransfer"),
            Some(PATH),
            None,
            gio::DBusSignalFlags::NONE,
            move |signal| {
                let Some((path, mime, serial)) =
                    signal.parameters.get::<(ObjectPath, String, u32)>()
                else {
                    return;
                };
                if path != owner || !FORMATS.contains(&mime.as_str()) {
                    return;
                }
                let ok = cache.transfer(&connection, &path, serial).is_ok();
                let _ = call(
                    &connection,
                    "SelectionWriteDone",
                    (&path, serial, ok).to_variant(),
                );
            },
        )
    }

    fn transfer(&self, bus: &gio::DBusConnection, path: &ObjectPath, serial: u32) -> Result<()> {
        let text = self
            .0
            .lock()
            .map_err(|_| "clipboard")?
            .clone()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(15))
            .ok_or("expired")?
            .1;
        let (reply, fds) = bus.call_with_unix_fd_list_sync(
            Some(DEST),
            PATH,
            IFACE,
            "SelectionWrite",
            Some(&(path, serial).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            500,
            None::<&gio::UnixFDList>,
            gio::Cancellable::NONE,
        )?;
        let (index,) = reply.get::<(Handle,)>().ok_or("clipboard handle")?;
        let fd = fds.ok_or("clipboard pipe")?.get(index.0)?;
        std::fs::File::from(fd).write_all(text.as_bytes())?;
        Ok(())
    }
}
