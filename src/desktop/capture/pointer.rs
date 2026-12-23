//! 本次 Portal 授权的相对鼠标。输入只从本端创建的有序直连通道进入。
use super::{DEST, Options, PATH, REMOTE, Result, clipboard, keyboard};
use gio::{
    glib::{Variant, variant::ObjectPath},
    prelude::*,
};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

pub(super) enum Target {
    Portal(
        gio::DBusConnection,
        ObjectPath,
        u32,
        Option<clipboard::Clipboard>,
    ),
    Pattern,
}

#[derive(Debug, PartialEq)]
enum Event {
    Motion(i32, i32),
    Wheel(i32),
    Left,
    Right,
    Down,
    Up,
    Key(u8, u32),
    Text(String),
    Paste(String),
}

fn parse(text: &str) -> Option<Event> {
    if let Some(value) = text.strip_prefix("t ") {
        return (!value.is_empty()
            && value.len() <= 256
            && value.chars().all(|c| keyboard::keysym(c).is_some()))
        .then(|| Event::Text(value.into()));
    }
    if let Some(value) = text.strip_prefix("p ") {
        return (!value.is_empty() && value.len() <= 4096 && !value.contains('\0'))
            .then(|| Event::Paste(value.into()));
    }
    if text.len() > 24 {
        return None;
    }
    let mut words = text.split(' ');
    let event = match words.next()? {
        "k" => Event::Key(
            words.next()?.parse::<u8>().ok().filter(|v| *v < 16)?,
            words
                .next()?
                .parse::<u32>()
                .ok()
                .filter(|v| keyboard::valid(*v))?,
        ),
        "m" => {
            let x = words.next()?.parse::<i32>().ok()?;
            let y = words.next()?.parse::<i32>().ok()?;
            if x.unsigned_abs().max(y.unsigned_abs()) > 512 {
                return None;
            }
            Event::Motion(x, y)
        }
        "s" => Event::Wheel(
            words
                .next()?
                .parse::<i32>()
                .ok()
                .filter(|v| (1..=8).contains(&v.unsigned_abs()))?,
        ),
        "l" => Event::Left,
        "r" => Event::Right,
        "d" => Event::Down,
        "u" => Event::Up,
        _ => return None,
    };
    words.next().is_none().then_some(event)
}

impl Target {
    fn emit(&self, event: &Event) -> Result<()> {
        let Self::Portal(bus, session, devices, clip) = self else {
            eprintln!("test pointer event");
            return Ok(());
        };
        match event {
            Event::Key(mask, key) if devices & 1 != 0 => {
                return keyboard::tap(bus, session, *mask, *key);
            }
            Event::Text(text) if devices & 1 != 0 => {
                for symbol in text.chars().filter_map(keyboard::keysym) {
                    keyboard::tap(bus, session, 0, symbol)?;
                }
                return Ok(());
            }
            Event::Paste(text) if devices & 1 != 0 => {
                if let Some(clipboard) = clip {
                    clipboard.offer(bus, session, text)?;
                    keyboard::tap(bus, session, 1, 118)?;
                }
                return Ok(());
            }
            _ if devices & 2 == 0 => return Ok(()),
            _ => {}
        }
        let notify = |name: &str, args: Variant| -> Result<()> {
            bus.call_sync(
                Some(DEST),
                PATH,
                REMOTE,
                name,
                Some(&args),
                None,
                gio::DBusCallFlags::NONE,
                250,
                gio::Cancellable::NONE,
            )?;
            Ok(())
        };
        let button = |code: i32, down: bool| {
            notify(
                "NotifyPointerButton",
                (session, Options::new(), code, u32::from(down)).to_variant(),
            )
        };
        match *event {
            Event::Motion(x, y) => notify(
                "NotifyPointerMotion",
                (session, Options::new(), f64::from(x), f64::from(y)).to_variant(),
            ),
            Event::Wheel(steps) => notify(
                "NotifyPointerAxisDiscrete",
                (session, Options::new(), 0u32, steps).to_variant(),
            ),
            Event::Left | Event::Right => {
                let code = if *event == Event::Left { 0x110 } else { 0x111 };
                button(code, true)?;
                button(code, false)
            }
            Event::Down => button(0x110, true),
            Event::Up => button(0x110, false),
            Event::Key(..) | Event::Text(_) | Event::Paste(_) => Ok(()),
        }
    }

    pub(super) fn attach(self, rtc: &gst::Element) -> Result<gst_webrtc::WebRTCDataChannel> {
        let flags = match &self {
            Self::Pattern => 7,
            Self::Portal(_, _, devices, clip) => *devices | if clip.is_some() { 4 } else { 0 },
        };
        let label = format!("input-{flags}");
        let channel = rtc
            .emit_by_name::<Option<gst_webrtc::WebRTCDataChannel>>(
                "create-data-channel",
                &[&label, &None::<gst::Structure>],
            )
            .ok_or("pointer channel")?;
        let (tx, rx) = mpsc::sync_channel(64);
        channel.connect_on_message_string(move |channel, text| {
            if let Some(event) = text.and_then(parse)
                && tx.try_send((Instant::now(), event)).is_err()
            {
                channel.close();
            }
        });
        let weak = channel.downgrade();
        // Portal 调用不阻塞 WebRTC 线程。过载、授权撤销或通道关闭时不回放积压点击。
        std::thread::spawn(move || {
            let mut held = false;
            loop {
                let (when, event) = match rx.recv_timeout(Duration::from_secs(3)) {
                    Ok(message) => message,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if held {
                            let _ = self.emit(&Event::Up);
                            held = false;
                        }
                        if weak.upgrade().is_none_or(|c| {
                            c.ready_state() == gst_webrtc::WebRTCDataChannelState::Closed
                        }) {
                            break;
                        }
                        continue;
                    }
                };
                let Some(channel) = weak.upgrade() else { break };
                if channel.ready_state() != gst_webrtc::WebRTCDataChannelState::Open {
                    break;
                }
                if when.elapsed() > Duration::from_millis(250) || self.emit(&event).is_err() {
                    channel.close();
                    break;
                }
                match event {
                    Event::Down => held = true,
                    Event::Up | Event::Left => held = false,
                    _ => {}
                }
            }
            if held {
                let _ = self.emit(&Event::Up);
            }
        });
        Ok(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_desktop_events() {
        assert_eq!(parse("k 1 99"), Some(Event::Key(1, 99)));
        assert_eq!(parse("t 你好"), Some(Event::Text("你好".into())));
        assert!(parse("k 16 99").is_none());
        assert!(parse("k 0 65507").is_none());
        assert!(parse(&format!("p {}", "x".repeat(4097))).is_none());
        assert_eq!(parse("m 12 -5"), Some(Event::Motion(12, -5)));
        assert_eq!(parse("s -2"), Some(Event::Wheel(-2)));
        for text in [
            "m 513 0",
            "m 0 -2147483648",
            "s 0",
            "s 9",
            "r l",
            "key 1",
            "m 3",
            "",
        ] {
            assert_eq!(parse(text), None, "reject {text}");
        }
    }
}
