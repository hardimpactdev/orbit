//! Hub nodes resource handlers and jobs.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

pub mod api;
pub mod operations;
pub use orbit_hub_core::{
    AppState, access, bootstrap, bus, bus_link, converge, db, extensions, firewall, lan, locks,
    logs, nats_auth, node_rename, objects, pki, power_notices, presence, realtime, redact,
    release_alerts, secret, ssh, validation,
};
pub mod vpn;

#[cfg(test)]
mod app;
