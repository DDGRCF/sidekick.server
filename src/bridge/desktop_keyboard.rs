//! 单次按键包含完整修饰键集合。组合键在同一工作线程按顺序按下并反向释放。
use super::{DEST, Options, PATH, REMOTE, Result};
use gio::{glib::variant::ObjectPath, prelude::*};

pub(super) fn keysym(c: char) -> Option<u32> {
    match c {
        '\n' | '\r' => Some(0xff0d),
        '\t' => Some(0xff09),
        _ if c.is_control() => None,
        _ if u32::from(c) <= 255 => Some(u32::from(c)),
        _ => Some(0x01000000 | u32::from(c)),
    }
}

pub(super) fn valid(key: u32) -> bool {
    matches!(key,0x20..=0x7e|0xa0..=0xff|0xff08|0xff09|0xff0d|0xff1b|0xff50..=0xff57|0xff63|0xffbe..=0xffc9|0xffff)
        || key
            .checked_sub(0x01000000)
            .and_then(char::from_u32)
            .and_then(keysym)
            == Some(key)
}

fn chord(mask: u8, key: u32, mut send: impl FnMut(u32, bool) -> Result<()>) -> Result<()> {
    let modifiers = [0xffe3, 0xffe9, 0xffe1, 0xffeb]; // Ctrl, Alt, Shift, Super
    let mut held = Vec::with_capacity(5);
    let mut result = Ok(());
    for symbol in modifiers
        .into_iter()
        .enumerate()
        .filter_map(|(i, k)| (mask & (1 << i) != 0).then_some(k))
        .chain([key])
    {
        held.push(symbol);
        if let Err(error) = send(symbol, true) {
            result = Err(error);
            break;
        }
    }
    for symbol in held.into_iter().rev() {
        let released = send(symbol, false);
        result = result.and(released);
    }
    result
}

pub(super) fn tap(
    bus: &gio::DBusConnection,
    session: &ObjectPath,
    mask: u8,
    key: u32,
) -> Result<()> {
    chord(mask, key, |symbol, down| {
        bus.call_sync(
            Some(DEST),
            PATH,
            REMOTE,
            "NotifyKeyboardKeysym",
            Some(
                &(
                    session,
                    Options::new(),
                    i32::try_from(symbol)?,
                    u32::from(down),
                )
                    .to_variant(),
            ),
            None,
            gio::DBusCallFlags::NONE,
            250,
            gio::Cancellable::NONE,
        )?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn modifiers_release_in_reverse_even_on_failure() {
        let mut events = Vec::new();
        let result = chord(5, 99, |key, down| {
            events.push((key, down));
            if key == 99 && down {
                return Err("denied".into());
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(
            events,
            [
                (0xffe3, true),
                (0xffe1, true),
                (99, true),
                (99, false),
                (0xffe1, false),
                (0xffe3, false)
            ]
        );
        assert_eq!(keysym('中'), Some(0x01004e2d));
        assert!(!valid(0xffe3));
        assert!(!valid(0x0100d800));
    }
}
