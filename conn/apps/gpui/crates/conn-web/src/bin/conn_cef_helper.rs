//! Standalone CEF helper subprocess binary for official signed Commander builds.
//!
//! Staged inside `Conn.app/Contents/MacOS/` under two signed names:
//! - `conn-cef-helper` (`dev.hardimpact.conn.cef-helper`, zero entitlements) for GPU,
//!   network, utility, and other non-renderer CEF subprocess roles.
//! - `conn-cef-renderer` (`dev.hardimpact.conn.cef-renderer`, `com.apple.security.cs.allow-jit`
//!   only) exclusively for `--type=renderer` subprocesses.
//!
//! Performs no GPUI, Tokio, or application initialization.

fn main() {
    #[cfg(target_os = "macos")]
    {
        let status = conn_web::register_early_malloc_zone();
        if !status.is_verified_at_slot_zero() {
            eprintln!(
                "conn-cef-helper: early malloc-zone registration was not verified at malloc_zones[0] ({status})"
            );
            std::process::exit(1);
        }
        std::process::exit(conn_web::run_standalone_helper());
    }

    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("conn-cef-helper: CEF helper subprocesses are only supported on macOS");
        std::process::exit(1);
    }
}
