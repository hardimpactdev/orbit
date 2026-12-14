//! The Gateway's one registration point for extensions. Each extension is its own crate (`crates/ext-<name>`) and
//! appears here on exactly one line, `<crate>::register(&mut registry);`. No other Gateway code names an extension;
//! `tests/extension_boundary.rs` fails the build when one does.

use orbit_extension::Registry;
pub use orbit_gateway_core::extensions::realtime_profile;

pub fn registry() -> &'static Registry {
    orbit_gateway_core::extensions::register(compose)
}

pub(crate) mod schedule;

/// The switch slugs of the extensions that only test builds register. `docs/openapi.json` never describes their
/// routes; each supplies its own MCP input.
#[cfg(test)]
pub(crate) const TEST_ONLY: [&str; 2] = ["probe", "probe-dependent"];

/// Whether a route belongs to an extension that only test builds register.
#[cfg(test)]
pub(crate) fn is_test_only(operation: &orbit_extension::Operation) -> bool {
    operation
        .extension
        .is_some_and(|slug| TEST_ONLY.contains(&slug))
}

/// Waits until every registered extension has drained the background work it started so far.
#[cfg(test)]
pub(crate) async fn settle_background() {
    for extension in registry().iter() {
        extension.background_settled().await;
    }
}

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
    orbit_ext_upcloud::register(&mut registry);
    // Test-only extensions that prove the switch.
    #[cfg(test)]
    orbit_ext_probe::register(&mut registry);
    #[cfg(test)]
    orbit_ext_probe_dependent::register(&mut registry);
    registry
}
