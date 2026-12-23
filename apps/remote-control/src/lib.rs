//! Remote Control: a Mac or VM's screen and input, served on port 3780 (TCP and UDP).
//!
//! The service relays between one viewer on `GET /screen/ws` and the capture and input helper
//! (`Orbit Remote Control Helper.app`, bundle id `dev.hardimpact.orbit.remote-control.helper`) on its Unix socket. Hub
//! connect tokens admit each viewer; hosts require the signed WireGuard peer and VMs require their gateway. See README.md.

pub mod auth;
pub mod config;
pub mod gateway;
pub mod host;
pub mod hub;
pub mod install;
#[cfg(any(target_os = "macos", test))]
pub mod link;
pub mod protocol;
pub mod server;
pub mod watch;
