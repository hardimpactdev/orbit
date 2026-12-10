//! Gateway instances resource handlers and jobs.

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
pub use orbit_gateway_core::{
    AppState, access, bootstrap, bus, converge, db, extensions, firewall, lan, locks, logs,
    nats_auth, objects, pki, power_notices, presence, realtime, redact, release_alerts, secret,
    split_services, ssh, validation,
};

pub use orbit_gateway_core::presets;

#[cfg(test)]
mod app;

pub use orbit_gateway_projects::{github, source};
