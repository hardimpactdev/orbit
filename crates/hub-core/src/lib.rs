//! Shared Hub state, persistence, transport, and operation runner.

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

/// Whether this build of the crate has its `test-fixtures` feature. Cargo unifies features across the selected
/// packages, so a test dependency can turn it on for a binary built beside it. `orbit-hub` refuses to be stamped as
/// a release with it (its `hub_release::BUILD_COMMIT`).
///
/// The build commit is read there and not in this crate. Cargo rebuilds a crate when a variable it reads at compile
/// time changes, and with it every crate that depends on it: read here, each release rebuilt every Hub crate.
pub const TEST_FIXTURES: bool = cfg!(feature = "test-fixtures");

pub mod api;
pub mod app;
pub mod asks;
pub mod development_mail;
pub mod egress;
pub mod extensions;
pub mod operations;
pub mod state;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod testing;
pub mod validation;
/// The Rust-owned operation definitions, for handler crates that register a defined route.
pub use orbit_hub_shared_operations;
pub use state::{AppState, Config, EffectiveBroker, Serving};
pub mod access;
#[cfg(test)]
mod agent_transport {
    mod tests;
}
pub mod bootstrap;
pub mod broker_probe;
pub mod bulk;
pub mod bus;
pub mod bus_access;
pub mod bus_link;
pub mod bus_orders;
pub mod bus_role;
pub mod conn_relay;
pub mod converge;
pub mod db;
pub mod extension_host;
pub mod firewall;
pub mod hub_backup;
pub mod lan;
#[cfg(test)]
#[path = "../tests/support/live_bus.rs"]
mod live_bus;
pub mod locks;
pub mod logs;
pub mod macos_signing;
pub mod managed;
pub mod nats_auth;
pub mod nats_config;
pub mod node_id;
pub mod node_rename;
pub mod node_requests;
pub mod node_wire;
pub mod objects;
pub mod pki;
pub mod power_notices;
pub mod presence;
pub mod presets;
pub mod ready;
pub mod realtime;
pub mod redact;
pub mod release_alerts;
pub mod release_assets;
pub mod release_pipelines;
pub mod release_storage;
pub mod remote_control;
pub mod remote_control_revoke;
pub mod scaleset_macos;
pub mod secret;
pub mod split_services;
pub mod ssh;
pub mod upcloud_client;
pub mod vpn_zone;
