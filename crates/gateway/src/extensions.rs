//! The Gateway's one registration point for extensions. Each extension is its own crate (`crates/ext-<name>`) and
//! appears here on exactly one line, `<crate>::register(&mut registry);`. No other Gateway code names an extension;
//! `tests/extension_boundary.rs` fails the build when one does.

use std::sync::LazyLock;

use orbit_extension::Registry;

static REGISTRY: LazyLock<Registry> = LazyLock::new(compose);

/// Every extension the Gateway knows, in registration order.
pub fn registry() -> &'static Registry {
    &REGISTRY
}

fn compose() -> Registry {
    let mut registry = Registry::new();
    orbit_ext_ai_router::register(&mut registry);
    orbit_ext_conn::register(&mut registry);
    // Test-only extensions that prove the switch.
    #[cfg(test)]
    orbit_ext_probe::register(&mut registry);
    #[cfg(test)]
    orbit_ext_probe_dependent::register(&mut registry);
    registry
}
