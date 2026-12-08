//! Guarded publication of files on the node.
//!
//! - [`file_publish`]: one file replaced whole through a candidate only this run created, synced, renamed and the folder
//!   synced.

mod file;

pub use file::{file_publish, FileMode};
