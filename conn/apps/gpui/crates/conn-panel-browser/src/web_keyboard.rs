//! Shared GPUI → Chromium (CEF / CDP) keyboard event mapping.
//!
//! Browser, isolated surfaces, DevTools and handover replay share the same sequenced
//! input. A physical press carries no text. Its optional Char carries the entire
//! layout-translated string, including any supplementary Unicode characters.

use conn_web::host_runtime::{HostView as BrowserView, key_down_inputs};
use conn_web::{EditCommand, KeyEvent as WebKeyEvent, KeyEventKind, Modifiers as WebModifiers};
use conn_web_proto::InputEvent;
use gpui_kit::{Keystroke, Modifiers as GpuiModifiers};
use serde_json::{Map, Value};

/// Standard macOS `Cmd+` frame edit shortcuts handled directly on the focused CEF frame so
/// system clipboard access works even with `javascript_access_clipboard` disabled.
#[must_use]
pub(crate) fn standard_edit_command(ks: &Keystroke) -> Option<EditCommand> {
    if !ks.modifiers.platform || ks.modifiers.control || ks.modifiers.alt {
        return None;
    }
    match (ks.key.as_str(), ks.modifiers.shift) {
        ("c", false) => Some(EditCommand::Copy),
        ("x", false) => Some(EditCommand::Cut),
        ("v", false) => Some(EditCommand::Paste),
        ("a", false) => Some(EditCommand::SelectAll),
        ("z", true) => Some(EditCommand::Redo),
        ("z", false) => Some(EditCommand::Undo),
        _ => None,
    }
}

/// Whether `ks` may change text in the page.
pub(crate) fn edits_text(ks: &Keystroke) -> bool {
    match standard_edit_command(ks) {
        Some(EditCommand::Copy | EditCommand::SelectAll) => false,
        Some(_) => true,
        None => ks.key_char.is_some() && !ks.modifiers.platform && !ks.modifiers.control,
    }
}

/// Dispatches a GPUI `KeyDownEvent` keystroke into a host page ([`BrowserView`]).
pub(crate) fn dispatch_key_down(view: &BrowserView, ks: &Keystroke, is_held: bool) {
    if crate::handover_queue::capturing()
        && crate::handover_queue::capture_key_down(view.page_id(), ks, is_held)
    {
        return;
    }
    if !view.send_cdp_fire_and_forget("Input.dispatchKeyEvent", cdp_key_down_params(ks, is_held)) {
        for event in key_down_events(ks, is_held) {
            view.input(event);
        }
        return;
    }
    if let Some(text) = printable_text(ks) {
        let params = serde_json::json!({
            "type": "char",
            "text": text,
            "unmodifiedText": unmodified_text_for(ks, text),
            "modifiers": cdp_modifiers(ks.modifiers),
            "autoRepeat": is_held,
        });
        let _ = view.send_cdp_fire_and_forget("Input.dispatchKeyEvent", params);
    }
}

/// Dispatches a GPUI `KeyUpEvent` keystroke into a host page ([`BrowserView`]).
pub(crate) fn dispatch_key_up(view: &BrowserView, ks: &Keystroke) {
    if crate::handover_queue::capture(
        view.page_id(),
        crate::handover_queue::QueuedInput::Event {
            event: conn_web::host_runtime::key_input(&fallback_key_up_event(ks)),
        },
    ) {
        return;
    }
    let params = cdp_key_up_params(ks);
    if view.send_cdp_fire_and_forget("Input.dispatchKeyEvent", params) {
        return;
    }
    view.send_key_event(fallback_key_up_event(ks));
}

/// Runs a standard edit command in a host page, or queues it while the page is handed over.
pub(crate) fn execute_edit_command(view: &BrowserView, command: EditCommand) {
    if crate::handover_queue::capture(
        view.page_id(),
        crate::handover_queue::QueuedInput::Edit {
            command: crate::handover_queue::proto_edit_command(command),
        },
    ) {
        return;
    }
    view.execute_edit_command(command);
}

/// Builds the `Input.dispatchKeyEvent` parameters for a key press.
#[must_use]
pub(crate) fn cdp_key_down_params(ks: &Keystroke, is_held: bool) -> Value {
    let modifiers = cdp_modifiers(ks.modifiers);
    let key = gpui_key_to_dom_key(ks);
    let code = gpui_key_to_dom_code(&ks.key);
    let windows_vk = gpui_key_to_windows_vk(&ks.key);
    let native_vk = gpui_key_to_macos_vk(&ks.key);
    let commands = macos_editing_commands(ks);
    let mut params = Map::new();
    params.insert("type".to_owned(), Value::from("rawKeyDown"));
    params.insert("modifiers".to_owned(), Value::from(modifiers));
    params.insert("key".to_owned(), Value::from(key));
    params.insert("windowsVirtualKeyCode".to_owned(), Value::from(windows_vk));
    params.insert("autoRepeat".to_owned(), Value::from(is_held));

    if let Some(code) = code {
        params.insert("code".to_owned(), Value::from(code));
    }
    if let Some(native_vk) = native_vk {
        params.insert("nativeVirtualKeyCode".to_owned(), Value::from(native_vk));
    }
    if !commands.is_empty() {
        params.insert(
            "commands".to_owned(),
            Value::Array(commands.iter().map(|&cmd| Value::from(cmd)).collect()),
        );
    }

    Value::Object(params)
}

/// Builds the `Input.dispatchKeyEvent` parameters for a key release.
#[must_use]
pub(crate) fn cdp_key_up_params(ks: &Keystroke) -> Value {
    let modifiers = cdp_modifiers(ks.modifiers);
    let key = gpui_key_to_dom_key(ks);
    let code = gpui_key_to_dom_code(&ks.key);
    let windows_vk = gpui_key_to_windows_vk(&ks.key);
    let native_vk = gpui_key_to_macos_vk(&ks.key);

    let mut params = Map::new();
    params.insert("type".to_owned(), Value::from("keyUp"));
    params.insert("modifiers".to_owned(), Value::from(modifiers));
    params.insert("key".to_owned(), Value::from(key));
    params.insert("windowsVirtualKeyCode".to_owned(), Value::from(windows_vk));

    if let Some(code) = code {
        params.insert("code".to_owned(), Value::from(code));
    }
    if let Some(native_vk) = native_vk {
        params.insert("nativeVirtualKeyCode".to_owned(), Value::from(native_vk));
    }

    Value::Object(params)
}

/// The same press sequence for live views, DevTools and handover replay.
pub(crate) fn key_down_events(ks: &Keystroke, is_held: bool) -> impl Iterator<Item = InputEvent> {
    key_down_inputs(&raw_key_down(ks, is_held), printable_text(ks))
}

fn raw_key_down(ks: &Keystroke, is_held: bool) -> WebKeyEvent {
    WebKeyEvent {
        kind: KeyEventKind::RawKeyDown,
        windows_key_code: gpui_key_to_windows_vk(&ks.key),
        native_key_code: gpui_key_to_macos_vk(&ks.key).unwrap_or(0xFF),
        character: cef_character(ks),
        unmodified_character: cef_unmodified_character(ks),
        modifiers: key_modifiers(ks.modifiers, is_held),
        is_system_key: cfg!(target_os = "windows") && ks.modifiers.alt,
    }
}

/// Fallback CEF `KeyUp` event used only when the CDP channel is unavailable.
#[must_use]
pub(crate) fn fallback_key_up_event(ks: &Keystroke) -> WebKeyEvent {
    WebKeyEvent {
        kind: KeyEventKind::KeyUp,
        ..raw_key_down(ks, false)
    }
}

/// CDP `Input.dispatchKeyEvent` modifier bitmask (`Alt=1, Ctrl=2, Meta=4, Shift=8`).
#[must_use]
pub(crate) const fn cdp_modifiers(modifiers: GpuiModifiers) -> u32 {
    let mut bits = 0;
    if modifiers.alt {
        bits |= 1;
    }
    if modifiers.control {
        bits |= 2;
    }
    if modifiers.platform {
        bits |= 4;
    }
    if modifiers.shift {
        bits |= 8;
    }
    bits
}

/// Maps a GPUI key name to its Chromium / Windows virtual key code.
#[must_use]
pub(crate) fn gpui_key_to_windows_vk(key: &str) -> i32 {
    match key {
        "backspace" => 0x08,
        "tab" => 0x09,
        "enter" => 0x0D,
        "escape" => 0x1B,
        "space" | " " => 0x20,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" => 0x2D,
        "delete" => 0x2E,
        "!" => i32::from(b'1'),
        "@" => i32::from(b'2'),
        "#" => i32::from(b'3'),
        "$" => i32::from(b'4'),
        "%" => i32::from(b'5'),
        "^" => i32::from(b'6'),
        "&" => i32::from(b'7'),
        "*" => i32::from(b'8'),
        "(" => i32::from(b'9'),
        ")" => i32::from(b'0'),
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        "f13" => 0x7C,
        "f14" => 0x7D,
        "f15" => 0x7E,
        "f16" => 0x7F,
        "f17" => 0x80,
        "f18" => 0x81,
        "f19" => 0x82,
        "f20" => 0x83,
        ";" | ":" => 0xBA,
        "=" | "+" => 0xBB,
        "," | "<" => 0xBC,
        "-" | "_" => 0xBD,
        "." | ">" => 0xBE,
        "/" | "?" => 0xBF,
        "`" | "~" => 0xC0,
        "[" | "{" => 0xDB,
        "\\" | "|" => 0xDC,
        "]" | "}" => 0xDD,
        "'" | "\"" => 0xDE,
        other => {
            let mut chars = other.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) if ch.is_ascii_alphabetic() => {
                    i32::from(ch.to_ascii_uppercase() as u8)
                }
                (Some(ch), None) if ch.is_ascii_digit() => i32::from(ch as u8),
                _ => 0,
            }
        }
    }
}

/// Maps a GPUI key name to its macOS Carbon virtual key code (`<HIToolbox/Events.h>` `kVK_*`).
#[must_use]
pub(crate) fn gpui_key_to_macos_vk(key: &str) -> Option<i32> {
    Some(match key {
        "a" | "A" => 0x00,
        "s" | "S" => 0x01,
        "d" | "D" => 0x02,
        "f" | "F" => 0x03,
        "h" | "H" => 0x04,
        "g" | "G" => 0x05,
        "z" | "Z" => 0x06,
        "x" | "X" => 0x07,
        "c" | "C" => 0x08,
        "v" | "V" => 0x09,
        "b" | "B" => 0x0B,
        "q" | "Q" => 0x0C,
        "w" | "W" => 0x0D,
        "e" | "E" => 0x0E,
        "r" | "R" => 0x0F,
        "y" | "Y" => 0x10,
        "t" | "T" => 0x11,
        "1" | "!" => 0x12,
        "2" | "@" => 0x13,
        "3" | "#" => 0x14,
        "4" | "$" => 0x15,
        "6" | "^" => 0x16,
        "5" | "%" => 0x17,
        "=" | "+" => 0x18,
        "9" | "(" => 0x19,
        "7" | "&" => 0x1A,
        "-" | "_" => 0x1B,
        "8" | "*" => 0x1C,
        "0" | ")" => 0x1D,
        "]" | "}" => 0x1E,
        "o" | "O" => 0x1F,
        "u" | "U" => 0x20,
        "[" | "{" => 0x21,
        "i" | "I" => 0x22,
        "p" | "P" => 0x23,
        "enter" => 0x24,
        "l" | "L" => 0x25,
        "j" | "J" => 0x26,
        "'" | "\"" => 0x27,
        "k" | "K" => 0x28,
        ";" | ":" => 0x29,
        "\\" | "|" => 0x2A,
        "," | "<" => 0x2B,
        "/" | "?" => 0x2C,
        "n" | "N" => 0x2D,
        "m" | "M" => 0x2E,
        "." | ">" => 0x2F,
        "tab" => 0x30,
        "space" | " " => 0x31,
        "`" | "~" => 0x32,
        "backspace" => 0x33,
        "escape" => 0x35,
        "f17" => 0x40,
        "f18" => 0x4F,
        "f19" => 0x50,
        "f20" => 0x5A,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f3" => 0x63,
        "f8" => 0x64,
        "f9" => 0x65,
        "f11" => 0x67,
        "f13" => 0x69,
        "f16" => 0x6A,
        "f14" => 0x6B,
        "f10" => 0x6D,
        "f12" => 0x6F,
        "f15" => 0x71,
        "insert" => 0x72,
        "home" => 0x73,
        "pageup" => 0x74,
        "delete" => 0x75,
        "f4" => 0x76,
        "end" => 0x77,
        "f2" => 0x78,
        "pagedown" => 0x79,
        "f1" => 0x7A,
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        _ => return None,
    })
}

/// Maps a GPUI keystroke to its W3C DOM `KeyboardEvent.key` value.
#[must_use]
pub(crate) fn gpui_key_to_dom_key(ks: &Keystroke) -> String {
    match ks.key.as_str() {
        "backspace" => "Backspace".to_owned(),
        "delete" => "Delete".to_owned(),
        "enter" => "Enter".to_owned(),
        "tab" => "Tab".to_owned(),
        "escape" => "Escape".to_owned(),
        "space" | " " => " ".to_owned(),
        "left" => "ArrowLeft".to_owned(),
        "right" => "ArrowRight".to_owned(),
        "up" => "ArrowUp".to_owned(),
        "down" => "ArrowDown".to_owned(),
        "home" => "Home".to_owned(),
        "end" => "End".to_owned(),
        "pageup" => "PageUp".to_owned(),
        "pagedown" => "PageDown".to_owned(),
        "insert" => "Insert".to_owned(),
        "f1" => "F1".to_owned(),
        "f2" => "F2".to_owned(),
        "f3" => "F3".to_owned(),
        "f4" => "F4".to_owned(),
        "f5" => "F5".to_owned(),
        "f6" => "F6".to_owned(),
        "f7" => "F7".to_owned(),
        "f8" => "F8".to_owned(),
        "f9" => "F9".to_owned(),
        "f10" => "F10".to_owned(),
        "f11" => "F11".to_owned(),
        "f12" => "F12".to_owned(),
        "f13" => "F13".to_owned(),
        "f14" => "F14".to_owned(),
        "f15" => "F15".to_owned(),
        "f16" => "F16".to_owned(),
        "f17" => "F17".to_owned(),
        "f18" => "F18".to_owned(),
        "f19" => "F19".to_owned(),
        "f20" => "F20".to_owned(),
        other => {
            if let Some(text) = ks
                .key_char
                .as_deref()
                .filter(|s| !s.is_empty() && !s.chars().all(char::is_control))
            {
                return text.to_owned();
            }
            if ks.modifiers.shift && other.len() == 1 && other.is_ascii() {
                return other.to_ascii_uppercase();
            }
            other.to_owned()
        }
    }
}

/// Maps a GPUI key name to its W3C DOM `KeyboardEvent.code` physical key identifier.
#[must_use]
pub(crate) fn gpui_key_to_dom_code(key: &str) -> Option<String> {
    let static_code = match key {
        "backspace" => "Backspace",
        "delete" => "Delete",
        "enter" => "Enter",
        "tab" => "Tab",
        "escape" => "Escape",
        "space" | " " => "Space",
        "left" => "ArrowLeft",
        "right" => "ArrowRight",
        "up" => "ArrowUp",
        "down" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        "pageup" => "PageUp",
        "pagedown" => "PageDown",
        "insert" => "Insert",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "f13" => "F13",
        "f14" => "F14",
        "f15" => "F15",
        "f16" => "F16",
        "f17" => "F17",
        "f18" => "F18",
        "f19" => "F19",
        "f20" => "F20",
        "-" | "_" => "Minus",
        "=" | "+" => "Equal",
        "[" | "{" => "BracketLeft",
        "]" | "}" => "BracketRight",
        "\\" | "|" => "Backslash",
        ";" | ":" => "Semicolon",
        "'" | "\"" => "Quote",
        "`" | "~" => "Backquote",
        "," | "<" => "Comma",
        "." | ">" => "Period",
        "/" | "?" => "Slash",
        "!" => "Digit1",
        "@" => "Digit2",
        "#" => "Digit3",
        "$" => "Digit4",
        "%" => "Digit5",
        "^" => "Digit6",
        "&" => "Digit7",
        "*" => "Digit8",
        "(" => "Digit9",
        ")" => "Digit0",
        other => {
            let mut chars = other.chars();
            return match (chars.next(), chars.next()) {
                (Some(ch), None) if ch.is_ascii_alphabetic() => {
                    Some(format!("Key{}", ch.to_ascii_uppercase()))
                }
                (Some(ch), None) if ch.is_ascii_digit() => Some(format!("Digit{ch}")),
                _ => None,
            };
        }
    };
    Some(static_code.to_owned())
}

/// Returns the Blink editing commands for a macOS keystroke (`editor_command_names.h`).
#[must_use]
pub(crate) fn macos_editing_commands(ks: &Keystroke) -> &'static [&'static str] {
    let m = ks.modifiers;

    // Standard macOS Cocoa / Emacs control bindings inside editable fields.
    if m.control && !m.platform && !m.alt {
        return match (ks.key.as_str(), m.shift) {
            ("a", false) => &["MoveToBeginningOfParagraph"],
            ("a", true) => &["MoveToBeginningOfParagraphAndModifySelection"],
            ("e", false) => &["MoveToEndOfParagraph"],
            ("e", true) => &["MoveToEndOfParagraphAndModifySelection"],
            ("b", false) => &["MoveBackward"],
            ("b", true) => &["MoveBackwardAndModifySelection"],
            ("f", false) => &["MoveForward"],
            ("f", true) => &["MoveForwardAndModifySelection"],
            ("p", false) => &["MoveUp"],
            ("p", true) => &["MoveUpAndModifySelection"],
            ("n", false) => &["MoveDown"],
            ("n", true) => &["MoveDownAndModifySelection"],
            ("d", false) => &["DeleteForward"],
            ("h", false) => &["DeleteBackward"],
            ("k", false) => &["DeleteToEndOfParagraph"],
            ("t", false) => &["Transpose"],
            ("y", false) => &["Yank"],
            ("o", false) => &["InsertNewlineIgnoringFieldEditor"],
            _ => &[],
        };
    }

    if m.control {
        return &[];
    }

    match (ks.key.as_str(), m.platform, m.alt, m.shift) {
        ("backspace", false, false, _) => &["DeleteBackward"],
        ("backspace", false, true, false) => &["DeleteWordBackward"],
        ("backspace", true, false, false) => &["DeleteToBeginningOfLine"],

        ("delete", false, false, _) => &["DeleteForward"],
        ("delete", false, true, false) => &["DeleteWordForward"],
        ("delete", true, false, false) => &["DeleteToEndOfLine"],

        ("left", false, false, false) => &["MoveLeft"],
        ("left", false, false, true) => &["MoveLeftAndModifySelection"],
        ("left", false, true, false) => &["MoveWordLeft"],
        ("left", false, true, true) => &["MoveWordLeftAndModifySelection"],
        ("left", true, false, false) => &["MoveToBeginningOfLine"],
        ("left", true, false, true) => &["MoveToBeginningOfLineAndModifySelection"],

        ("right", false, false, false) => &["MoveRight"],
        ("right", false, false, true) => &["MoveRightAndModifySelection"],
        ("right", false, true, false) => &["MoveWordRight"],
        ("right", false, true, true) => &["MoveWordRightAndModifySelection"],
        ("right", true, false, false) => &["MoveToEndOfLine"],
        ("right", true, false, true) => &["MoveToEndOfLineAndModifySelection"],

        ("up", false, false, false) => &["MoveUp"],
        ("up", false, false, true) => &["MoveUpAndModifySelection"],
        ("up", false, true, false) => &["MoveBackward", "MoveToBeginningOfParagraph"],
        ("up", false, true, true) => &["MoveParagraphBackwardAndModifySelection"],
        ("up", true, false, false) => &["MoveToBeginningOfDocument"],
        ("up", true, false, true) => &["MoveToBeginningOfDocumentAndModifySelection"],

        ("down", false, false, false) => &["MoveDown"],
        ("down", false, false, true) => &["MoveDownAndModifySelection"],
        ("down", false, true, false) => &["MoveForward", "MoveToEndOfParagraph"],
        ("down", false, true, true) => &["MoveParagraphForwardAndModifySelection"],
        ("down", true, false, false) => &["MoveToEndOfDocument"],
        ("down", true, false, true) => &["MoveToEndOfDocumentAndModifySelection"],

        ("home", false, false, false) => &["ScrollToBeginningOfDocument"],
        ("home", false, false, true) => &["MoveToBeginningOfDocumentAndModifySelection"],
        ("end", false, false, false) => &["ScrollToEndOfDocument"],
        ("end", false, false, true) => &["MoveToEndOfDocumentAndModifySelection"],

        ("pageup", false, false, false) => &["ScrollPageBackward"],
        ("pageup", false, false, true) => &["PageUpAndModifySelection"],
        ("pageup", false, true, false) => &["MovePageUp"],
        ("pagedown", false, false, false) => &["ScrollPageForward"],
        ("pagedown", false, false, true) => &["PageDownAndModifySelection"],
        ("pagedown", false, true, false) => &["MovePageDown"],

        _ => &[],
    }
}

fn printable_text(ks: &Keystroke) -> Option<&str> {
    if ks.modifiers.platform || ks.modifiers.control {
        return None;
    }
    match ks.key.as_str() {
        "enter" => Some("\r"),
        "space" | " " => Some(" "),
        // macOS may report private-use characters for navigation keys.
        key if named_key_cocoa_char(key).is_some() => None,
        _ => ks
            .key_char
            .as_deref()
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control)),
    }
}

fn unmodified_text_for(ks: &Keystroke, text: &str) -> String {
    match ks.key.as_str() {
        "enter" => "\r".to_owned(),
        "space" | " " => " ".to_owned(),
        other => {
            let mut chars = other.chars();
            match (chars.next(), chars.next()) {
                (Some(ch), None) if !ch.is_control() => other.to_owned(),
                _ => text.to_owned(),
            }
        }
    }
}

fn named_key_cocoa_char(key: &str) -> Option<u16> {
    Some(match key {
        "backspace" => 0x0008,
        "tab" => 0x0009,
        "enter" => 0x000D,
        "escape" => 0x001B,
        "space" | " " => 0x0020,
        "up" => 0xF700,
        "down" => 0xF701,
        "left" => 0xF702,
        "right" => 0xF703,
        "f1" => 0xF704,
        "f2" => 0xF705,
        "f3" => 0xF706,
        "f4" => 0xF707,
        "f5" => 0xF708,
        "f6" => 0xF709,
        "f7" => 0xF70A,
        "f8" => 0xF70B,
        "f9" => 0xF70C,
        "f10" => 0xF70D,
        "f11" => 0xF70E,
        "f12" => 0xF70F,
        "delete" => 0xF728,
        "home" => 0xF729,
        "end" => 0xF72B,
        "pageup" => 0xF72C,
        "pagedown" => 0xF72D,
        _ => return None,
    })
}

fn cef_character(ks: &Keystroke) -> u16 {
    if let Some(code) = named_key_cocoa_char(&ks.key) {
        return code;
    }
    ks.key_char
        .as_deref()
        .and_then(single_char_utf16)
        .or_else(|| single_char_utf16(&ks.key))
        .unwrap_or(0)
}

fn cef_unmodified_character(ks: &Keystroke) -> u16 {
    if let Some(code) = named_key_cocoa_char(&ks.key) {
        return code;
    }
    single_char_utf16(&ks.key).unwrap_or(0)
}

fn single_char_utf16(text: &str) -> Option<u16> {
    let mut units = text.encode_utf16();
    let unit = units.next()?;
    units.next().is_none().then_some(unit)
}

const fn key_modifiers(modifiers: GpuiModifiers, is_repeat: bool) -> WebModifiers {
    WebModifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        command: modifiers.platform,
        left_button: false,
        middle_button: false,
        right_button: false,
        is_repeat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_web_proto::KeyPhase;

    fn keystroke(key: &str, key_char: Option<&str>, modifiers: GpuiModifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.to_owned(),
            key_char: key_char.map(str::to_owned),
        }
    }

    #[test]
    fn key_contract_printable_repeat_shift_option_emoji_and_enter() {
        let plain = GpuiModifiers::default();
        for (key, translated, mods, held, expected) in [
            ("a", "a", plain, false, "a"),
            ("a", "a", plain, true, "a"),
            (
                "1",
                "!",
                GpuiModifiers {
                    shift: true,
                    ..plain
                },
                false,
                "!",
            ),
            ("2", "€", GpuiModifiers { alt: true, ..plain }, false, "€"),
            ("e", "😀", plain, false, "😀"),
            ("space", " ", plain, false, " "),
            ("enter", "\n", plain, false, "\r"),
        ] {
            let ks = keystroke(key, Some(translated), mods);
            let events: Vec<_> = key_down_events(&ks, held).collect();
            assert!(
                matches!(events.as_slice(), [
                InputEvent::Key { phase: KeyPhase::Down, text: None, modifiers: down, .. },
                InputEvent::Key { phase: KeyPhase::Char, text: Some(text), modifiers, .. },
            ] if text == expected && down == modifiers && modifiers.shift == mods.shift && modifiers.alt == mods.alt),
                "key={key}, held={held}, events={events:?}"
            );
            assert_eq!(raw_key_down(&ks, held).modifiers.is_repeat, held);
            assert_eq!(cdp_key_down_params(&ks, held)["autoRepeat"], held);
        }
    }

    #[test]
    fn key_contract_navigation_and_edit_shortcuts_never_type_text() {
        let plain = GpuiModifiers::default();
        for key in [
            "backspace",
            "delete",
            "left",
            "right",
            "up",
            "down",
            "escape",
            "tab",
        ] {
            let cocoa = char::from_u32(u32::from(named_key_cocoa_char(key).expect("named key")))
                .expect("Cocoa character");
            let ks = keystroke(key, Some(&cocoa.to_string()), plain);
            let events: Vec<_> = key_down_events(&ks, false).collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [InputEvent::Key {
                        phase: KeyPhase::Down,
                        text: None,
                        ..
                    }]
                ),
                "{key}: {events:?}"
            );
        }
        for (key, shift, command) in [
            ("c", false, EditCommand::Copy),
            ("v", false, EditCommand::Paste),
            ("x", false, EditCommand::Cut),
            ("a", false, EditCommand::SelectAll),
            ("z", false, EditCommand::Undo),
            ("z", true, EditCommand::Redo),
        ] {
            let ks = keystroke(
                key,
                Some(key),
                GpuiModifiers {
                    platform: true,
                    shift,
                    ..plain
                },
            );
            assert_eq!(standard_edit_command(&ks), Some(command));
            assert_eq!(printable_text(&ks), None);
        }
    }

    #[test]
    fn key_contract_each_surface_registers_one_forwarder() {
        for (name, source) in [
            ("browser", include_str!("browser.rs")),
            ("isolated", include_str!("isolated_surface.rs")),
        ] {
            for call in [
                ".on_key_down(",
                ".on_key_up(",
                ".handle_key_down(",
                ".handle_key_up(",
                "web_keyboard::dispatch_key_down(",
                "web_keyboard::dispatch_key_up(",
            ] {
                assert_eq!(source.matches(call).count(), 1, "{name} {call}");
            }
            assert!(
                !source.contains(".handle_input("),
                "{name} has a second text input path"
            );
        }
    }

    #[test]
    fn backspace_maps_to_delete_backward_and_real_macos_keycode() {
        let ks = keystroke("backspace", None, GpuiModifiers::default());
        let params = cdp_key_down_params(&ks, false);

        assert_eq!(params["type"], "rawKeyDown");
        assert_eq!(params["key"], "Backspace");
        assert_eq!(params["code"], "Backspace");
        assert_eq!(params["windowsVirtualKeyCode"], 0x08);
        assert_eq!(params["nativeVirtualKeyCode"], 0x33);
        assert_eq!(params["commands"], serde_json::json!(["DeleteBackward"]));
        assert!(params.get("text").is_none());

        let fallback = raw_key_down(&ks, false);
        assert_eq!(key_down_events(&ks, false).count(), 1);
        assert_eq!(fallback.windows_key_code, 0x08);
        assert_eq!(fallback.native_key_code, 0x33);
        assert_eq!(fallback.character, 0x08);
        assert_eq!(
            fallback.unmodified_character, 0x08,
            "must never leak `'b'` from \"backspace\""
        );
    }

    #[test]
    fn modified_backspace_and_forward_delete_emit_macos_editing_commands() {
        let opt_bs = keystroke(
            "backspace",
            None,
            GpuiModifiers {
                alt: true,
                ..Default::default()
            },
        );
        assert_eq!(
            cdp_key_down_params(&opt_bs, false)["commands"],
            serde_json::json!(["DeleteWordBackward"])
        );

        let cmd_bs = keystroke(
            "backspace",
            None,
            GpuiModifiers {
                platform: true,
                ..Default::default()
            },
        );
        assert_eq!(
            cdp_key_down_params(&cmd_bs, false)["commands"],
            serde_json::json!(["DeleteToBeginningOfLine"])
        );

        let fwd_del = keystroke("delete", None, GpuiModifiers::default());
        let fwd_params = cdp_key_down_params(&fwd_del, false);
        assert_eq!(fwd_params["key"], "Delete");
        assert_eq!(fwd_params["code"], "Delete");
        assert_eq!(fwd_params["windowsVirtualKeyCode"], 0x2E);
        assert_eq!(fwd_params["nativeVirtualKeyCode"], 0x75);
        assert_eq!(fwd_params["commands"], serde_json::json!(["DeleteForward"]));

        let opt_del = keystroke(
            "delete",
            None,
            GpuiModifiers {
                alt: true,
                ..Default::default()
            },
        );
        assert_eq!(
            cdp_key_down_params(&opt_del, false)["commands"],
            serde_json::json!(["DeleteWordForward"])
        );
    }

    #[test]
    fn arrow_navigation_and_selection_commands_match_macos_conventions() {
        let cases = [
            ("left", GpuiModifiers::default(), vec!["MoveLeft"]),
            (
                "left",
                GpuiModifiers {
                    shift: true,
                    ..Default::default()
                },
                vec!["MoveLeftAndModifySelection"],
            ),
            (
                "left",
                GpuiModifiers {
                    alt: true,
                    ..Default::default()
                },
                vec!["MoveWordLeft"],
            ),
            (
                "left",
                GpuiModifiers {
                    alt: true,
                    shift: true,
                    ..Default::default()
                },
                vec!["MoveWordLeftAndModifySelection"],
            ),
            (
                "left",
                GpuiModifiers {
                    platform: true,
                    ..Default::default()
                },
                vec!["MoveToBeginningOfLine"],
            ),
            (
                "right",
                GpuiModifiers {
                    platform: true,
                    shift: true,
                    ..Default::default()
                },
                vec!["MoveToEndOfLineAndModifySelection"],
            ),
            (
                "up",
                GpuiModifiers {
                    platform: true,
                    ..Default::default()
                },
                vec!["MoveToBeginningOfDocument"],
            ),
            (
                "down",
                GpuiModifiers {
                    platform: true,
                    ..Default::default()
                },
                vec!["MoveToEndOfDocument"],
            ),
        ];
        for (key, mods, expected) in cases {
            let ks = keystroke(key, None, mods);
            let params = cdp_key_down_params(&ks, false);
            assert_eq!(
                params["commands"],
                serde_json::json!(expected),
                "key={key} mods={mods:?}"
            );
        }
    }

    #[test]
    fn printable_enter_and_tab_map_cleanly() {
        let d = keystroke("d", Some("d"), GpuiModifiers::default());
        let d_params = cdp_key_down_params(&d, false);
        assert_eq!(d_params["type"], "rawKeyDown");
        assert_eq!(d_params["key"], "d");
        assert_eq!(d_params["code"], "KeyD");
        assert!(d_params.get("text").is_none());
        assert!(d_params.get("unmodifiedText").is_none());
        assert_eq!(d_params["windowsVirtualKeyCode"], i32::from(b'D'));
        assert_eq!(d_params["nativeVirtualKeyCode"], 0x02);
        assert!(d_params.get("commands").is_none());

        // Layout-translated Option character (e.g. Dutch/macOS Option+2 -> `€`).
        let euro = keystroke(
            "2",
            Some("€"),
            GpuiModifiers {
                alt: true,
                ..Default::default()
            },
        );
        let euro_params = cdp_key_down_params(&euro, false);
        assert_eq!(euro_params["type"], "rawKeyDown");
        assert_eq!(euro_params["key"], "€");
        assert_eq!(euro_params["code"], "Digit2");
        assert!(euro_params.get("text").is_none());
        assert_eq!(euro_params["modifiers"], 1);

        // Plain Enter inserts `\r`; Cmd+Enter stays `rawKeyDown` with no text.
        let enter = keystroke("enter", Some("\n"), GpuiModifiers::default());
        let enter_params = cdp_key_down_params(&enter, false);
        assert_eq!(enter_params["type"], "rawKeyDown");
        assert_eq!(enter_params["key"], "Enter");
        assert_eq!(enter_params["code"], "Enter");
        assert!(enter_params.get("text").is_none());
        assert_eq!(enter_params["nativeVirtualKeyCode"], 0x24);

        let cmd_enter = keystroke(
            "enter",
            None,
            GpuiModifiers {
                platform: true,
                ..Default::default()
            },
        );
        let cmd_enter_params = cdp_key_down_params(&cmd_enter, false);
        assert_eq!(cmd_enter_params["type"], "rawKeyDown");
        assert!(cmd_enter_params.get("text").is_none());

        // Tab does not inject literal `\t` text so focus traversal works across form inputs.
        let tab = keystroke("tab", Some("\t"), GpuiModifiers::default());
        let tab_params = cdp_key_down_params(&tab, false);
        assert_eq!(tab_params["type"], "rawKeyDown");
        assert_eq!(tab_params["key"], "Tab");
        assert_eq!(tab_params["code"], "Tab");
        assert_eq!(tab_params["nativeVirtualKeyCode"], 0x30);
        assert!(tab_params.get("text").is_none());
    }

    #[test]
    fn key_up_and_standard_edit_commands_do_not_corrupt_codes_or_hijack_shifted_shortcuts() {
        let up = cdp_key_up_params(&keystroke("escape", None, GpuiModifiers::default()));
        assert_eq!(up["type"], "keyUp");
        assert_eq!(up["key"], "Escape");
        assert_eq!(up["code"], "Escape");
        assert_eq!(up["windowsVirtualKeyCode"], 0x1B);
        assert_eq!(up["nativeVirtualKeyCode"], 0x35);

        assert_eq!(
            standard_edit_command(&keystroke(
                "c",
                None,
                GpuiModifiers {
                    platform: true,
                    ..Default::default()
                }
            )),
            Some(EditCommand::Copy)
        );
        assert_eq!(
            standard_edit_command(&keystroke(
                "c",
                None,
                GpuiModifiers {
                    platform: true,
                    shift: true,
                    ..Default::default()
                }
            )),
            None,
            "Cmd+Shift+C must reach the page rather than being hijacked as Copy"
        );
        assert_eq!(
            standard_edit_command(&keystroke(
                "z",
                None,
                GpuiModifiers {
                    platform: true,
                    shift: true,
                    ..Default::default()
                }
            )),
            Some(EditCommand::Redo)
        );
    }

    #[test]
    fn fallback_never_leaks_named_key_initials_or_zero_native_keycode() {
        for (name, expected_native, expected_char) in [
            ("backspace", 0x33, 0x0008),
            ("delete", 0x75, 0xF728),
            ("enter", 0x24, 0x000D),
            ("escape", 0x35, 0x001B),
            ("left", 0x7B, 0xF702),
            ("right", 0x7C, 0xF703),
            ("tab", 0x30, 0x0009),
            ("space", 0x31, 0x0020),
        ] {
            let ks = keystroke(name, None, GpuiModifiers::default());
            let up = fallback_key_up_event(&ks);
            assert_eq!(up.native_key_code, expected_native, "native vk for {name}");
            assert_eq!(
                up.unmodified_character, expected_char,
                "unmodified_character for {name}"
            );
            assert_ne!(
                up.native_key_code, 0,
                "non-A key {name} must not map to kVK_ANSI_A (0)"
            );
        }
    }
}
