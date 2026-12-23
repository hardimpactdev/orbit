//! Mac screen video, input and clipboard over a WebSocket with optional UDP video.
//! The wire format is shared with the existing screen protocol in conn_ws.

pub mod client;
pub mod protocol;

pub use client::{
    CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED, ScreenClientError,
    ScreenClientEvent, ScreenCloseReason, ScreenCommandSender, ScreenSendError, ScreenSession,
    ScreenTransportStats, connect_node_screen, connect_screen, decode_ws_message, screen_ws_url,
};
pub use protocol::*;
