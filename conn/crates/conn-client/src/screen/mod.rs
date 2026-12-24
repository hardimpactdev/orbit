//! Mac screen video, input and clipboard over a WebSocket with optional UDP video.
//! The wire format is `contracts/screen-transport`, shared with the Remote Control service.

pub mod client;
pub mod protocol;

pub use client::{
    RECOVERY_FAILED, ScreenClientError, ScreenClientEvent, ScreenCloseReason, ScreenCommandSender,
    ScreenSendError, ScreenSession, ScreenTransportStats, connect_node_screen, connect_screen,
    decode_ws_message, screen_ws_url,
};
pub use protocol::*;
