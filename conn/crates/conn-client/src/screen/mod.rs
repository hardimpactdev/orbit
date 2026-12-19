//! The Conn screen view: a Mac's desktop as H.264 video, with input and clipboard, over
//! `GET /api/screen/ws`. GPUI-free, so the desktop and iPhone apps share it.
//!
//! [`protocol`] holds the message types and framing. They live in the server's wire crate
//! (`conn_ws::screen`), so `conn-server`, which relays them, and the clients share one
//! definition.

pub mod protocol;

pub use protocol::*;
