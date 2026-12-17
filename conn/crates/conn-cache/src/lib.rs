#![forbid(unsafe_code)]

//! The thread engine both native apps use, on the device database (`engine.rs`).

mod db;
mod engine;
pub mod outbox;
mod rows;
pub use db::{RemoteChildWork, ThreadIndex, Window};
pub use engine::{
    Coverage, Engine, Images, Peek, Pending, Settings, is_thread_not_found_error, peek,
};
pub use outbox::{
    Delivery, NewMessage, Outbox, OutboxEntry, OutboxError, OutboxFile, OutboxScope, OutboxState,
    SendIntent, Transport, TurnState, UploadFailure, deliver, outbox_path, seen_message_ids,
};
