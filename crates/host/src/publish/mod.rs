//! Guarded publication of files on the node.
//!
//! - [`caddy_publish`] / [`caddy_publish_locked`]: one Caddyfile, published only over the revision the caller read,
//!   validated under a reserved candidate name before it takes the live name, then the unit reloads and the installed
//!   file is checked again under Orbit's private root-owned flock.
//! - [`caddy_sites_publish`] / [`caddy_sites_publish_locked`]: a prefix-scoped set of `sites/*.caddy` files validated
//!   against the live Caddyfile, swapped atomically with revision guarding, reloaded, and verified under the same lock.
//! - [`caddy_reload`] / [`caddy_reload_locked`]: reloads Caddy under the same lock.
//! - [`file_publish`]: one file replaced whole through a candidate only this run created, synced, renamed and the folder
//!   synced.

mod caddy;
mod file;

pub use caddy::{
    caddy_publish, caddy_publish_locked, caddy_reload, caddy_reload_locked, caddy_sites_publish,
    caddy_sites_publish_locked, caddy_sites_revision, CaddyReload, SitesPublished,
};
pub use file::{file_publish, FileMode};
