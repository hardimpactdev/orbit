//! Guarded publication of configuration that a service reloads.
//!
//! - [`caddy_publish`]: one Caddyfile, published only over the revision the caller read, validated under a reserved
//!   candidate name before it takes the live name, then the unit reloads and the installed file is checked again.

mod caddy;

pub use caddy::caddy_publish;
