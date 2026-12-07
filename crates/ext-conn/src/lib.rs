//! The conn extension (switch `conn`): what Conn devices read from the Gateway, and their live events.
//!
//! Live events go over the Gateway's NATS (Orbit's ADR 0275): `realtime:show` (core) says where to connect,
//! `realtime:auth` ([`realtime`]) grants a credential scoped to one profile, and [`events`] holds the events this
//! extension sends through the Gateway's publish hook.

pub mod events;
pub mod realtime;

use laravel::routing::Router;
use orbit_extension::{Extension, Registry};

/// The extension's switch slug.
pub const SLUG: &str = "conn";

#[derive(Debug)]
struct Conn;

impl Extension for Conn {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Conn: profiles and settings for Conn devices, and their live events over NATS."
    }

    fn routes(&self, route: &mut Router) {
        realtime::routes(route);
    }
}

/// Adds the conn extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Conn);
}
