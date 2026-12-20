//! Multi-process proof of the CEF host socket and shared-memory frame ring.
//!
//! The suite is macOS-only (see `ipc_shm/macos.rs`); elsewhere this binary does nothing.

#[cfg(target_os = "macos")]
#[path = "ipc_shm/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
}
