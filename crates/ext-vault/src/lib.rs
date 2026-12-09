//! Gateway-side Vaultwarden access through the pinned official Bitwarden CLI.
//!
//! The CLI owns authentication and encryption. Each synchronous run gets a private
//! RAM-backed directory and ends with logout and directory removal. Call the runner
//! on a blocking worker when integrating it with an async service.

mod item;
mod process;
mod ram;
mod runner;

pub use item::{ApiKey, Collection, DatabaseItem, Field, Item};
pub use runner::{BwRunner, Error, Vaultwarden};
