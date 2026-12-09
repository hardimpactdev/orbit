//! The Gateway's one registration point for extensions. Each extension is its own crate (`crates/ext-<name>`) and
//! appears here on exactly one line, `<crate>::register(&mut registry);`. No other Gateway code names an extension;
//! `tests/extension_boundary.rs` fails the build when one does.

use std::sync::LazyLock;

use orbit_extension::{DatabaseCredentialTarget, Registry};

pub(crate) mod schedule;

static REGISTRY: LazyLock<Registry> = LazyLock::new(compose);

/// Every extension the Gateway knows, in registration order.
pub fn registry() -> &'static Registry {
    &REGISTRY
}

pub async fn reconcile_runtime(slug: &str) {
    if let Some(extension) = registry().find(slug)
        && let Err(error) = extension.reconcile_runtime().await
    {
        tracing::warn!(extension = slug, code = %error.code, "extension runtime could not be reconciled");
    }
}

/// Resolves a node's realtime profile through the enabled extensions that own profile data.
pub(crate) async fn realtime_profile(node: &str) -> crate::api::ApiResult<Option<i64>> {
    let enabled = crate::db::extensions::enabled().await?;
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Some(profile) = extension.realtime_profile(node).await? {
            return Ok(Some(profile));
        }
    }
    Ok(None)
}

/// Dispatches database credential invalidations after the SQLite write has committed.
pub async fn database_credentials_changed(targets: &[DatabaseCredentialTarget]) {
    if targets.is_empty() {
        return;
    }
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!("could not read enabled extensions for a database credential change");
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.database_credentials_changed(targets).await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "database credential hook failed"
            );
        }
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
