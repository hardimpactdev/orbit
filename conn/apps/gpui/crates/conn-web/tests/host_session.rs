//! Process proof of `conn_web::host_client::HostSession` against scripted host processes.
//!
//! The suite is macOS-only (see `host_session/macos.rs`); elsewhere this binary does nothing.

#[cfg(target_os = "macos")]
#[path = "host_session/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
}
