//! The system's own close, minimise and zoom buttons of a window.

use gpui_kit::Window;

/// `window`'s `NSWindow`, or `None` where there is none (tests).
#[cfg(target_os = "macos")]
pub(crate) fn ns_window(window: &Window) -> Option<objc2::rc::Retained<objc2::runtime::AnyObject>> {
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let handle = HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return None;
    };
    // SAFETY: `handle.ns_view` is the window's live NSView, used on the main thread while `window`
    // is borrowed. `-[NSView window]` returns the view's window or nil.
    unsafe {
        let view: &AnyObject = handle.ns_view.cast::<AnyObject>().as_ref();
        objc2::msg_send![view, window]
    }
}

/// Shows or hides the three buttons.
#[cfg(target_os = "macos")]
pub(crate) fn set_shown(window: &Window, shown: bool) {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;

    // `NSWindowCloseButton`, `NSWindowMiniaturizeButton` and `NSWindowZoomButton` (NSWindow.h).
    const BUTTONS: [usize; 3] = [0, 1, 2];
    let Some(ns_window) = ns_window(window) else {
        return;
    };
    for button in BUTTONS {
        // SAFETY: `-[NSWindow standardWindowButton:]` returns the button or nil, and
        // `-[NSView setHidden:]` takes a BOOL, both on the main thread.
        unsafe {
            let button: Option<Retained<AnyObject>> =
                objc2::msg_send![&*ns_window, standardWindowButton: button];
            if let Some(button) = button {
                let _: () = objc2::msg_send![&*button, setHidden: !shown];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn set_shown(_window: &Window, _shown: bool) {}

/// What AppKit has for `window`: its style, shadow, buttons, corner radius and material.
#[cfg(all(target_os = "macos", feature = "automation"))]
pub(crate) fn facts(window: &Window) -> Option<serde_json::Value> {
    use objc2::msg_send;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject};

    // `NSWindowStyleMaskResizable` and `NSWindowStyleMaskFullScreen` (NSWindow.h).
    const RESIZABLE: usize = 1 << 3;
    const FULL_SCREEN: usize = 1 << 14;
    let ns_window = ns_window(window)?;
    let effect_class = AnyClass::get(c"NSVisualEffectView")?;
    // SAFETY: documented getters of NSWindow, NSView, NSButton and NSVisualEffectView on the main
    // thread, each with its declared return type; `objectAtIndex:` is asked only below `count`.
    unsafe {
        let style: usize = msg_send![&*ns_window, styleMask];
        let shadow: bool = msg_send![&*ns_window, hasShadow];
        let opaque: bool = msg_send![&*ns_window, isOpaque];
        let key: bool = msg_send![&*ns_window, isKeyWindow];
        let buttons: Vec<bool> = (0_usize..3)
            .map(|button| {
                let button: Option<Retained<AnyObject>> =
                    msg_send![&*ns_window, standardWindowButton: button];
                button.is_some_and(|button| {
                    let hidden: bool = msg_send![&*button, isHidden];
                    !hidden
                })
            })
            .collect();
        let content: Option<Retained<AnyObject>> = msg_send![&*ns_window, contentView];
        let subviews: Retained<AnyObject> = msg_send![&*content?, subviews];
        let count: usize = msg_send![&*subviews, count];
        let materials: Vec<(isize, isize)> = (0..count)
            .filter_map(|at| {
                let view: Retained<AnyObject> = msg_send![&*subviews, objectAtIndex: at];
                let is_effect: bool = msg_send![&*view, isKindOfClass: effect_class];
                is_effect.then(|| (msg_send![&*view, material], msg_send![&*view, state]))
            })
            .collect();
        Some(serde_json::json!({
            "resizable": style & RESIZABLE != 0,
            "fullScreen": style & FULL_SCREEN != 0,
            "shadow": shadow,
            "opaque": opaque,
            "key": key,
            "buttons": buttons,
            "materials": materials,
        }))
    }
}

#[cfg(all(not(target_os = "macos"), feature = "automation"))]
pub(crate) fn facts(_window: &Window) -> Option<serde_json::Value> {
    None
}
