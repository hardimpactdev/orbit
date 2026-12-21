//! The native window observer (`conn_web::native_windows`) counts a real window: created and
//! ordered on screen, however briefly. The CEF host's zero count is only proof because of this.
//!
//! `harness = false`: AppKit creates windows on the main thread only.

#[cfg(target_os = "macos")]
fn main() {
    use conn_web::native_windows::{self, NativeWindowCounts};

    assert_eq!(
        native_windows::counts(),
        NativeWindowCounts::default(),
        "nothing counted before the observer is installed"
    );
    assert!(native_windows::install_observer(), "installed");
    assert!(
        native_windows::install_observer(),
        "installing again is harmless"
    );
    assert_eq!(
        native_windows::counts().total(),
        0,
        "installing shows no window"
    );
    native_windows::probe_with_a_window();
    let seen = native_windows::counts();
    assert!(
        seen.created >= 1,
        "the window's creation was seen: {seen:?}"
    );
    assert!(
        seen.ordered >= 1,
        "its ordering on screen was seen: {seen:?}"
    );
    println!("test a_real_window_is_observed ... ok ({seen:?})");
    println!("\ntest result: ok. 1 passed; 0 failed");
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("native_windows: skipped (macOS only)");
}
