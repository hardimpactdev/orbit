//! Services shared by the node agent and its integration tests.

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

#[cfg(target_os = "linux")]
pub use orbit_broker_handoff as broker_handoff;
#[cfg(unix)]
pub mod bus;
#[cfg(unix)]
pub mod bus_orders;
pub mod conn_guest;
pub mod conn_relay;
#[cfg(unix)]
pub mod credentials;
#[cfg(all(test, unix))]
mod test_bus;
#[cfg(test)]
mod test_nats;

/// The node's way to the Hub, and what the Hub gives notice of there.
pub use orbit_ai_forwarder::{Notice, Uplink};

/// The public vulnerability advisories on the node that runs Metrics, and what they say about a locked package.
#[cfg(target_os = "linux")]
pub mod advisories;
/// What the node that runs Metrics answers the Dashboard.
#[cfg(target_os = "linux")]
pub mod dashboard;
pub mod dependencies;
pub mod hub_calls;
#[cfg(unix)]
pub mod identity;
#[cfg(unix)]
pub mod journal;
pub mod lan_controller;
pub mod lane;
#[cfg(unix)]
pub mod orders;
pub mod package_evidence;
pub mod pins;
pub mod provider_cli;
pub mod remote_control_terminal;
#[cfg(target_os = "linux")]
pub mod scaleset_runner;
pub mod stage;
pub mod task_check;
/// The Tasks report of the node that runs Metrics, and the facts it computes that from.
#[cfg(unix)]
pub mod task_insights;
pub mod task_sync;
/// NATS or the message bus, and the way from the one to the other.
#[cfg(unix)]
pub mod transport;
