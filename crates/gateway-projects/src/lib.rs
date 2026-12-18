//! Gateway projects resource handlers and jobs.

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
use orbit_gateway_core::orbit_gateway_operations;
pub use orbit_gateway_core::{
    AppState, access, bootstrap, bus, converge, db, extensions, firewall, lan, locks, logs,
    nats_auth, objects, pki, power_notices, presence, realtime, redact, release_alerts, secret,
    ssh, validation,
};
pub mod github;
pub mod source;
pub use orbit_gateway_core::presets;

#[cfg(test)]
mod app;
