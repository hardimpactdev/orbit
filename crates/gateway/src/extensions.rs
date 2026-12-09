//! The Gateway's one registration point for extensions. Each extension is its own crate (`crates/ext-<name>`) and
//! appears here on exactly one line, `<crate>::register(&mut registry);`. No other Gateway code names an extension;
//! `tests/extension_boundary.rs` fails the build when one does.

use std::sync::LazyLock;

use orbit_extension::{DatabaseUser, Registry};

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

/// Dispatches additional user invalidations after their SQLite write has committed.
pub async fn database_users_changed(users: &[DatabaseUser]) {
    if users.is_empty() {
        return;
    }
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!("could not read enabled extensions for a database user change");
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.database_users_changed(users).await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "database user hook failed"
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
    orbit_ext_vault::register(&mut registry);
    // Test-only extensions that prove the switch.
    #[cfg(test)]
    orbit_ext_probe::register(&mut registry);
    #[cfg(test)]
    orbit_ext_probe_dependent::register(&mut registry);
    registry
}
