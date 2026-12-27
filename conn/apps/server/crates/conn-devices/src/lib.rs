//! iOS Simulators and Android Emulators for agents, on the Macs Orbit lets this Instance's agents
//! use. `README.md` says how a device opens and what ends it.
//!
//! - [`tool_api`]: `device_list`, `device_open`, `device_screenshot`, `device_close`.
//! - [`command`]: the command `device_open` returns.
//! - [`Devices`]: the sessions behind both, through [`MacAccess`].

pub mod command;
mod errors;
pub mod http;
mod macs;
mod model;
mod png;
mod service;
pub mod tool_api;

pub use conn_hub_api::contract::device_relay::Action;
pub use errors::DeviceError;
pub use macs::{CommandOwner, MacAccess};
pub use service::{Devices, remove_retired_access};

/// Locks a std mutex. A poisoned lock means a thread panicked while it held it: a bug, and with
/// `panic = "abort"` the release build already stopped there.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("conn-devices lock poisoned")
}
