//! The `conn` extension: what Conn devices read from the Gateway besides held sessions.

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
        "Conn devices share their settings through profiles."
    }
}

/// Adds the conn extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Conn);
}
