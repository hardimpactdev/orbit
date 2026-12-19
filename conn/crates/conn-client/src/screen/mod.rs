//! The Conn screen view: a Mac's desktop as H.264 video, with input and clipboard, over
//! `GET /api/screen/ws`. GPUI-free, so the desktop and iPhone apps share it.
//!
//! [`protocol`] holds the message types and framing. They live in the server's wire crate
//! (`conn_ws::screen`), so `conn-server`, which relays them, and the clients share one
//! definition. [`client`] fetches `GET /api/screen/status` and opens the socket.

pub mod client;
pub mod protocol;

pub use client::{
    CLOSE_HELPER_GONE, CLOSE_REVOKED, SCREEN_STATUS_TIMEOUT, ScreenClientError, ScreenClientEvent,
    ScreenCloseReason, ScreenCommandSender, ScreenProbeOutcome, ScreenProbeRejection,
    ScreenSendError, ScreenSession, ScreenStatusResponse, connect_screen, decode_ws_message,
    fetch_screen_status, screen_ws_url,
};
pub use protocol::*;
