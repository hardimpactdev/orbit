//! Shared Gateway state, persistence, transport, and operation runner.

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

/// The commit a release build is stamped with: `ORBIT_HUB_BUILD_COMMIT`, else `ORBIT_GATEWAY_BUILD_COMMIT`.
pub const BUILD_COMMIT: Option<&str> = match option_env!("ORBIT_HUB_BUILD_COMMIT") {
    Some(commit) => Some(commit),
    None => option_env!("ORBIT_GATEWAY_BUILD_COMMIT"),
};

// Cargo unifies features across selected packages. A stamped Gateway must never
// ship the loopback-only provider client from a test dependency.
#[cfg(feature = "test-fixtures")]
const _: () = assert!(
    BUILD_COMMIT.is_none(),
    "build the Gateway release without test-fixtures"
);

pub mod api;
pub mod app;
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
pub mod bootstrap;
pub mod broker_probe;
pub mod bulk;
pub mod bus;
pub mod bus_enrollment;
pub mod bus_orders;
pub mod conn_relay;
pub mod converge;
pub mod db;
pub mod extension_host;
pub mod firewall;
pub mod hub_backup;
pub mod lan;
pub mod locks;
pub mod logs;
pub mod macos_signing;
pub mod managed;
pub mod nats_auth;
pub mod nats_config;
pub mod node_requests;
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
