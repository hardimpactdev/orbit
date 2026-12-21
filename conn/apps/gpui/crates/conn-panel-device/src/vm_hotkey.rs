//! The Mac screen view's hand-off with the Annotator on this Mac.
//!
//! The Annotator's capture hotkey is a system-wide hotkey, so macOS hands it to the host's
//! Annotator before Commander sees it. While the VM viewport has keyboard focus, Commander
//! announces that with the distributed notification [`FOCUS_NOTIFICATION`]; the Annotator then
//! posts [`FORWARD_NOTIFICATION`] with the chord instead of capturing, and Commander taps it on
//! the VM. GPUI-free and pure, so every rule is unit-tested.

use conn_client::screen::mods;
use conn_video::distributed::{UserInfo, UserInfoValue};

/// Posted on every change of whether the VM viewport has focus:
/// `{"focused": Bool, "pid": Int}`.
pub(super) const FOCUS_NOTIFICATION: &str = "com.nckrtl.conn.vm-viewer-focus";
/// Posted by the Annotator for a hotkey to pass to the VM: `{"keyCode": Int, "modifiers": Int}`.
pub(super) const FORWARD_NOTIFICATION: &str = "com.nckrtl.annotator.forward-hotkey";

/// Carbon modifier bits (`Events.h`), as the Annotator registers its hotkey with.
pub(super) mod carbon {
    pub(crate) const CMD_KEY: i64 = 0x100;
    pub(crate) const SHIFT_KEY: i64 = 0x200;
    pub(crate) const OPTION_KEY: i64 = 0x800;
    pub(crate) const CONTROL_KEY: i64 = 0x1000;
}

/// The screen protocol's `mods` bits for a Carbon modifier mask. Other Carbon bits (Caps Lock,
/// the right-hand variants) are ignored.
pub(super) const fn carbon_to_mods(carbon: i64) -> u32 {
    let mut bits = 0;
    if carbon & carbon::CMD_KEY != 0 {
        bits |= mods::COMMAND;
    }
    if carbon & carbon::SHIFT_KEY != 0 {
        bits |= mods::SHIFT;
    }
    if carbon & carbon::OPTION_KEY != 0 {
        bits |= mods::OPTION;
    }
    if carbon & carbon::CONTROL_KEY != 0 {
        bits |= mods::CONTROL;
    }
    bits
}

/// The screen protocol's key name for a macOS virtual key code (`kVK_*`) of a physical
/// US-layout key: letters, digits, F-keys and punctuation, plus space, return, tab, escape and
/// backspace. `None` for any other code.
pub(super) const fn key_name(key_code: i64) -> Option<&'static str> {
    Some(match key_code {
        0x00 => "a",
        0x01 => "s",
        0x02 => "d",
        0x03 => "f",
        0x04 => "h",
        0x05 => "g",
        0x06 => "z",
        0x07 => "x",
        0x08 => "c",
        0x09 => "v",
        0x0B => "b",
        0x0C => "q",
        0x0D => "w",
        0x0E => "e",
        0x0F => "r",
        0x10 => "y",
        0x11 => "t",
        0x12 => "1",
        0x13 => "2",
        0x14 => "3",
        0x15 => "4",
        0x16 => "6",
        0x17 => "5",
        0x18 => "=",
        0x19 => "9",
        0x1A => "7",
        0x1B => "-",
        0x1C => "8",
        0x1D => "0",
        0x1E => "]",
        0x1F => "o",
        0x20 => "u",
        0x21 => "[",
        0x22 => "i",
        0x23 => "p",
        0x24 => "enter",
        0x25 => "l",
        0x26 => "j",
        0x27 => "'",
        0x28 => "k",
        0x29 => ";",
        0x2A => "\\",
        0x2B => ",",
        0x2C => "/",
        0x2D => "n",
        0x2E => "m",
        0x2F => ".",
        0x30 => "tab",
        0x31 => "space",
        0x32 => "`",
        0x33 => "backspace",
        0x35 => "escape",
        0x7A => "f1",
        0x78 => "f2",
        0x63 => "f3",
        0x76 => "f4",
        0x60 => "f5",
        0x61 => "f6",
        0x62 => "f7",
        0x64 => "f8",
        0x65 => "f9",
        0x6D => "f10",
        0x67 => "f11",
        0x6F => "f12",
        0x69 => "f13",
        0x6B => "f14",
        0x71 => "f15",
        0x6A => "f16",
        0x40 => "f17",
        0x4F => "f18",
        0x50 => "f19",
        0x5A => "f20",
        _ => return None,
    })
}

/// A chord the Annotator asked Commander to pass to the VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ForwardedChord {
    pub(super) key: &'static str,
    pub(super) mods: u32,
}

/// The chord in a [`FORWARD_NOTIFICATION`]'s `userInfo`, or `None` when `keyCode` is missing or
/// unmapped. A missing `modifiers` is a bare key.
pub(super) fn parse_forward(info: &UserInfo) -> Option<ForwardedChord> {
    let key = key_name(*info.get("keyCode")?)?;
    let mods = carbon_to_mods(info.get("modifiers").copied().unwrap_or(0));
    Some(ForwardedChord { key, mods })
}

/// What decides whether the VM viewer counts as focused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FocusGate {
    /// The viewport holds keyboard focus and its window is the key window.
    pub(super) in_key_window: bool,
    /// The panel shows a selected VM.
    pub(super) showing: bool,
    /// The screen session is connected.
    pub(super) connected: bool,
    /// The epoch input would go out with, if any.
    pub(super) epoch: Option<u64>,
}

impl FocusGate {
    /// Whether the viewer is focused on a connected session that can take input.
    pub(super) const fn focused(&self) -> bool {
        self.in_key_window && self.showing && self.connected && self.epoch.is_some()
    }

    /// The chord to tap on the VM for a forward notification, or `None` while the viewer is not
    /// focused (whatever Capture shortcuts and the safe-key list say).
    pub(super) fn forward(&self, info: &UserInfo) -> Option<ForwardedChord> {
        if !self.focused() {
            return None;
        }
        parse_forward(info)
    }
}

/// The focus last announced, so only changes are posted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct FocusAnnouncer {
    announced: bool,
}

impl FocusAnnouncer {
    /// The value to post when `focused` differs from the last one announced. Nothing has been
    /// announced at first, which reads as unfocused.
    pub(super) const fn update(&mut self, focused: bool) -> Option<bool> {
        if self.announced == focused {
            return None;
        }
        self.announced = focused;
        Some(focused)
    }
}

/// The `userInfo` of a [`FOCUS_NOTIFICATION`].
pub(super) fn focus_user_info(focused: bool) -> [(&'static str, UserInfoValue); 2] {
    [
        ("focused", UserInfoValue::Bool(focused)),
        ("pid", UserInfoValue::Int(i64::from(std::process::id()))),
    ]
}

/// Posts a [`FOCUS_NOTIFICATION`]. A no-op off macOS; tests record it instead.
#[cfg_attr(
    test,
    expect(
        dead_code,
        reason = "tests record announcements instead of posting them"
    )
)]
pub(super) fn post_focus(focused: bool) {
    conn_video::distributed::post(FOCUS_NOTIFICATION, &focus_user_info(focused));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(key_code: i64, modifiers: i64) -> UserInfo {
        UserInfo::from([
            ("keyCode".to_owned(), key_code),
            ("modifiers".to_owned(), modifiers),
        ])
    }

    const READY: FocusGate = FocusGate {
        in_key_window: true,
        showing: true,
        connected: true,
        epoch: Some(3),
    };

    #[test]
    fn maps_us_layout_key_codes() {
        for (code, name) in [
            (0x00, "a"),
            (0x0B, "b"),
            (0x2E, "m"),
            (0x06, "z"),
            (0x1D, "0"),
            (0x12, "1"),
            (0x19, "9"),
            (0x1B, "-"),
            (0x18, "="),
            (0x21, "["),
            (0x2A, "\\"),
            (0x32, "`"),
            (0x2F, "."),
            (0x7A, "f1"),
            (0x6F, "f12"),
            (0x5A, "f20"),
            (0x31, "space"),
        ] {
            assert_eq!(key_name(code), Some(name), "kVK {code:#x}");
        }
        let letters = (0..=0x7F)
            .filter_map(key_name)
            .filter(|k| k.len() == 1 && k.chars().all(|c| c.is_ascii_lowercase()))
            .count();
        assert_eq!(letters, 26, "every letter maps once");
        for code in [0x0A, 0x34, 0x37, 0x38, 0x3A, 0x7B, 0x52, 0xFF, -1, 1 << 40] {
            assert_eq!(key_name(code), None, "kVK {code:#x} is not mapped");
        }
    }

    #[test]
    fn converts_carbon_modifiers() {
        assert_eq!(carbon_to_mods(0), 0, "no modifiers");
        assert_eq!(carbon_to_mods(carbon::CMD_KEY), mods::COMMAND, "cmdKey");
        assert_eq!(carbon_to_mods(carbon::SHIFT_KEY), mods::SHIFT, "shiftKey");
        assert_eq!(
            carbon_to_mods(carbon::OPTION_KEY),
            mods::OPTION,
            "optionKey"
        );
        assert_eq!(
            carbon_to_mods(carbon::CONTROL_KEY),
            mods::CONTROL,
            "controlKey"
        );
        assert_eq!(
            carbon_to_mods(0x100 | 0x800),
            mods::COMMAND | mods::OPTION,
            "the default ⌥⌘A"
        );
        assert_eq!(
            carbon_to_mods(0x100 | 0x200 | 0x800 | 0x1000),
            mods::COMMAND | mods::SHIFT | mods::OPTION | mods::CONTROL,
            "all four"
        );
        assert_eq!(
            carbon_to_mods(0x400 | 0x2000 | 0x4000 | 0x8000 | 0x80),
            0,
            "Caps Lock, right-hand and button bits are ignored"
        );
    }

    #[test]
    fn parses_forward_notifications() {
        assert_eq!(
            parse_forward(&info(0x00, 0x900)),
            Some(ForwardedChord {
                key: "a",
                mods: mods::COMMAND | mods::OPTION,
            }),
            "⌥⌘A"
        );
        assert_eq!(
            parse_forward(&UserInfo::from([("keyCode".to_owned(), 0x7A)])),
            Some(ForwardedChord { key: "f1", mods: 0 }),
            "no modifiers is a bare key"
        );
        assert_eq!(parse_forward(&info(0x37, 0x100)), None, "unmapped key code");
        assert_eq!(
            parse_forward(&UserInfo::from([("modifiers".to_owned(), 0x100)])),
            None,
            "no key code"
        );
    }

    #[test]
    fn forwards_only_while_focused_on_a_connected_session() {
        let chord = info(0x00, 0x900);
        assert!(READY.forward(&chord).is_some(), "focused and connected");
        for (gate, why) in [
            (
                FocusGate {
                    in_key_window: false,
                    ..READY
                },
                "viewport not focused or window not key",
            ),
            (
                FocusGate {
                    showing: false,
                    ..READY
                },
                "no VM shown",
            ),
            (
                FocusGate {
                    connected: false,
                    ..READY
                },
                "no session",
            ),
            (
                FocusGate {
                    epoch: None,
                    ..READY
                },
                "no input epoch",
            ),
            (FocusGate::default(), "nothing at all"),
        ] {
            assert!(!gate.focused(), "{why}: not focused");
            assert_eq!(gate.forward(&chord), None, "{why}: nothing is forwarded");
        }
    }

    #[test]
    fn announces_focus_changes_once() {
        let mut a = FocusAnnouncer::default();
        assert_eq!(a.update(false), None, "starts unfocused: nothing to post");
        // Focus, then a duplicate render.
        assert_eq!(a.update(READY.focused()), Some(true), "focus");
        assert_eq!(a.update(READY.focused()), None, "no duplicate");
        // Blur.
        let blurred = FocusGate {
            in_key_window: false,
            ..READY
        };
        assert_eq!(a.update(blurred.focused()), Some(false), "blur");
        assert_eq!(a.update(blurred.focused()), None, "no duplicate");
        assert_eq!(a.update(READY.focused()), Some(true), "refocus");

        // A reconnect drops the epoch, then the new socket's first frame brings one back.
        let reconnecting = FocusGate {
            connected: false,
            epoch: None,
            ..READY
        };
        assert_eq!(a.update(reconnecting.focused()), Some(false), "disconnect");
        let connected_no_frame = FocusGate {
            epoch: None,
            ..READY
        };
        assert_eq!(
            a.update(connected_no_frame.focused()),
            None,
            "connected without a usable epoch is still unfocused"
        );
        assert_eq!(a.update(READY.focused()), Some(true), "reconnected");

        // A VM switch stops the old session before the new one connects.
        let switching = FocusGate {
            connected: false,
            epoch: None,
            ..READY
        };
        assert_eq!(a.update(switching.focused()), Some(false), "VM switch");
        assert_eq!(a.update(READY.focused()), Some(true), "the new VM is live");

        // Window deactivation and reactivation.
        assert_eq!(a.update(blurred.focused()), Some(false), "deactivated");
        assert_eq!(a.update(READY.focused()), Some(true), "reactivated");

        // Hidden panel or closed screen.
        let hidden = FocusGate {
            showing: false,
            ..READY
        };
        assert_eq!(a.update(hidden.focused()), Some(false), "hidden");
        assert_eq!(
            a.update(false),
            None,
            "teardown after hide posts nothing more"
        );
    }

    #[test]
    fn notification_names_match_the_annotator() {
        assert_eq!(
            FOCUS_NOTIFICATION, "com.nckrtl.conn.vm-viewer-focus",
            "focus"
        );
        assert_eq!(
            FORWARD_NOTIFICATION, "com.nckrtl.annotator.forward-hotkey",
            "forward"
        );
    }

    #[test]
    fn focus_user_info_carries_this_pid() {
        let [focused, pid] = focus_user_info(true);
        assert_eq!(focused, ("focused", UserInfoValue::Bool(true)), "focused");
        assert_eq!(
            pid,
            ("pid", UserInfoValue::Int(i64::from(std::process::id()))),
            "pid"
        );
    }
}
