//! A continuous watch on native AppKit windows in this process.
//!
//! The persistent CEF host (`conn-cef-host`) must never put a native window on screen: its
//! pages' dialogs, pickers and downloads go to its controller instead. [`install_observer`]
//! hooks, once and for the rest of the process's life, every way AppKit creates a window
//! (`NSWindow`'s designated initializers, so panels, alerts and sheets too) or orders one on
//! screen (ordering, modal sessions, sheets, Save/Open panels, key and main window changes), and
//! [`counts`] reports what it saw. A transient panel that opens and closes between two looks is
//! still counted.
//!
//! The hooks live in `native/appkit_hooks.m`; nothing here is `unsafe` to call.

/// What the observer saw since [`install_observer`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeWindowCounts {
    /// Windows created (`NSWindow` and every subclass).
    pub created: u64,
    /// Windows ordered on screen, or made key and ordered front.
    pub ordered: u64,
    /// Modal runs: `runModalForWindow:`, modal sessions, `NSAlert` and Save/Open panels.
    pub modal: u64,
    /// Sheets begun.
    pub sheets: u64,
    /// Window notifications (became key or main, sheet, occlusion change).
    pub notified: u64,
}

impl NativeWindowCounts {
    /// Everything observed; zero means no native window was made or shown.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.created + self.ordered + self.modal + self.sheets + self.notified
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn conn_web_install_window_observer() -> bool;
    fn conn_web_window_counts(out: *mut u64);
    fn conn_web_window_observer_probe();
}

/// Installs the observer for the rest of the process's life; later calls do nothing. Returns
/// `false` where there is no AppKit (off macOS).
pub fn install_observer() -> bool {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: the shim takes no arguments and installs its hooks exactly once
        // (`dispatch_once`); it is safe from any thread.
        unsafe { conn_web_install_window_observer() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// What the observer saw so far; all zero before [`install_observer`].
#[must_use]
pub fn counts() -> NativeWindowCounts {
    #[cfg(target_os = "macos")]
    {
        let mut out = [0u64; 5];
        // SAFETY: `out` is a live, writable array of the five counters the shim fills.
        unsafe { conn_web_window_counts(out.as_mut_ptr()) };
        let [created, ordered, modal, sheets, notified] = out;
        NativeWindowCounts {
            created,
            ordered,
            modal,
            sheets,
            notified,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        NativeWindowCounts::default()
    }
}

/// Creates, shows and closes one offscreen native window, so a test can prove the observer sees
/// it. Never call it in the CEF host. Call on the main thread; does nothing off macOS.
#[doc(hidden)]
pub fn probe_with_a_window() {
    #[cfg(target_os = "macos")]
    // SAFETY: the shim takes no arguments; the caller runs it on the main thread, as AppKit
    // requires for windows.
    unsafe {
        conn_web_window_observer_probe();
    }
}
