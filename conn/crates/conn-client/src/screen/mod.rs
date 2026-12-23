//! Mac screen video, input and clipboard over a WebSocket with optional UDP video.
//! The wire format is shared with the existing screen protocol in conn_ws.

pub mod client;
pub mod protocol;

pub use client::{
    CLOSE_HELPER_GONE, CLOSE_REPLACED, CLOSE_REVOKED, CLOSE_SCREEN_DISABLED, SCREEN_STATUS_TIMEOUT,
    ScreenClientError, ScreenClientEvent, ScreenCloseReason, ScreenCommandSender,
    ScreenProbeOutcome, ScreenProbeRejection, ScreenSendError, ScreenSession, ScreenStatusResponse,
    ScreenTransportStats, connect_host_screen, connect_node_screen, connect_screen,
    decode_ws_message, fetch_screen_status, host_screen_ws_url, screen_ws_url,
};
pub use protocol::*;
