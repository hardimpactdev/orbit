//! The Gateway's one registration point for extensions. Each extension is its own crate (`crates/ext-<name>`) and
//! appears here on exactly one line, `<crate>::register(&mut registry);`. No other Gateway code names an extension;
//! `tests/extension_boundary.rs` fails the build when one does.

use orbit_extension::Registry;
pub use orbit_gateway_core::extensions::realtime_profile;

pub fn registry() -> &'static Registry {
    orbit_gateway_core::extensions::register(compose)
}

pub(crate) mod schedule;

pub async fn reconcile_runtime(slug: &str) {
    if let Some(extension) = registry().find(slug)
        && let Err(error) = extension.reconcile_runtime().await
    {
        tracing::warn!(extension = slug, code = %error.code, "extension runtime could not be reconciled");
    }
}

fn compose() -> Registry {
    let mut registry = Registry::new();
    orbit_ext_ai_router::register(&mut registry);
    orbit_ext_conn::register(&mut registry);
    orbit_ext_documents::register(&mut registry);
    orbit_ext_tasks::register(&mut registry);
    orbit_ext_factory::register(&mut registry);
    orbit_ext_vault::register(&mut registry);
    orbit_ext_metrics::register(&mut registry);
    orbit_ext_analytics::register(&mut registry);
    // Test-only extensions that prove the switch.
    #[cfg(test)]
    orbit_ext_probe::register(&mut registry);
    #[cfg(test)]
    orbit_ext_probe_dependent::register(&mut registry);
    registry
}
