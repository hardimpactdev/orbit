//! iOS Simulators and Android Emulators, for agents and for the Device panel. `README.md` lists
//! what is served and how it is proven.
//!
//! - [`tool_api`]: `device_list`, `device_open`, `device_screenshot`, `device_close`, on the Macs
//!   Orbit lets this Instance's agents use ([`MacAccess`]).
//! - [`command`]: the command `device_open` returns.
//! - [`Devices`]: the service behind both, and behind `device.*`, `subscribeDeviceState` and the
//!   hub proxy of the Device panel, on its own hosts: this machine, or a Mac over SSH.

mod actions;
mod agent;
pub mod command;
mod errors;
pub mod generated;
mod host;
pub mod http;
mod hub;
mod local;
mod loopback;
mod macs;
pub mod model;
mod process;
pub mod proxy;
mod service;
mod ssh;
pub mod tool_api;
mod tools;

pub use conn_hub_api::contract::device_relay::Action;
pub use errors::DeviceError;
pub use generated::{AGENT_DEVICE_VERSION, DEVICE_HUB_VERSION};
pub use hub::png_dimensions;
pub use macs::{CommandOwner, MacAccess};
pub use service::{BoxFuture, Config, Devices, SettingsAccess};
pub use ssh::SshConfig;

/// Locks a std mutex. A poisoned lock means a thread panicked while it held it: a bug, and with
/// `panic = "abort"` the release build already stopped there.
pub(crate) fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("conn-devices lock poisoned")
}
