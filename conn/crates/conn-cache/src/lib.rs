#![forbid(unsafe_code)]

//! The thread engine both native apps use, on the device database (`engine.rs`).

mod db;
mod engine;
pub mod outbox;
mod rows;
pub use db::{RemoteChildWork, ThreadIndex, Window};
pub use outbox::{
    Delivery, NewMessage, Outbox, OutboxEntry, OutboxError, OutboxFile, OutboxScope, OutboxState,
    SendIntent, Transport, TurnState, UploadFailure, deliver, seen_message_ids,
};
pub use engine::{Engine, Images, Peek, Pending, Settings, is_thread_not_found_error, peek};
