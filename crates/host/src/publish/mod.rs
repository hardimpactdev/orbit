//! Guarded publication of files on the node.
//!
//! - [`caddy_publish`]: one Caddyfile, published only over the revision the caller read, validated under a reserved
//!   candidate name before it takes the live name, then the unit reloads and the installed file is checked again.
//! - [`file_publish`]: one file replaced whole through a candidate only this run created, synced, renamed and the folder
//!   synced.

mod caddy;
mod file;

pub use caddy::caddy_publish;
pub use file::{file_publish, FileMode};
