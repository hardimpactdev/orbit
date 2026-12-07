//! A test-only extension that depends on the `probe` extension, to prove the dependency rules of the switch. The
//! Gateway registers it only in its tests.

use orbit_extension::{Extension, Registry};

/// The switch slug.
pub const SLUG: &str = "probe-dependent";

#[derive(Debug)]
struct ProbeDependent;

impl Extension for ProbeDependent {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "A test extension that needs the probe extension."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["probe"]
    }
}

/// Adds the extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(ProbeDependent);
}
