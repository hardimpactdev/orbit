//! Multi-process proof of the panel service: real `conn-panel-service` daemons and real shell
//! processes through `conn_panel_service::client`.
//!
//! The suite is macOS-only (see `multi_process/macos.rs`); elsewhere this binary does nothing.

#[cfg(target_os = "macos")]
#[path = "multi_process/macos.rs"]
mod macos;

fn main() {
    #[cfg(target_os = "macos")]
    macos::main();
}
