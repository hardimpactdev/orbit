//! Multi-process proof of the persistent CEF host: a real `conn-cef-host` daemon (stub backend)
//! and real client processes speaking through `conn_web::proxy`.
//!
//! The suite is macOS-only (see `multi_process/macos.rs`); elsewhere this binary does nothing.

#[cfg(target_os = "macos")]
#[path = "multi_process/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
}
