//! Typed calls to extensions registered by the Gateway binary.

use orbit_extension::{DatabaseCredentialTarget, Registry};
use std::sync::{LazyLock, OnceLock};

static REGISTRY: OnceLock<Registry> = OnceLock::new();
static EMPTY: LazyLock<Registry> = LazyLock::new(Registry::new);

pub fn register(compose: impl FnOnce() -> Registry) -> &'static Registry {
    REGISTRY.get_or_init(compose)
}

pub fn registry() -> &'static Registry {
    REGISTRY.get().unwrap_or(&EMPTY)
}

/// Resolves a node's realtime profile through the enabled extensions that own profile data.
pub async fn realtime_profile(node: &str) -> crate::api::ApiResult<Option<i64>> {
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

/// Dispatches post-converge hooks without changing the node Operation's outcome.
pub async fn node_converged(node: &str) {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!(
                node,
                "could not read enabled extensions after node convergence"
            );
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.node_converged(node).await {
            tracing::warn!(
                node,
                extension = extension.slug(),
                code = error.code,
                "node converge hook failed"
            );
        }
    }
}

/// Tells enabled extensions that a Project's default finished a create or deploy successfully. A hook failure is
/// logged and never changes the default's Operation.
pub async fn default_seed_ready(project: i64) {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!(
                project,
                "could not read enabled extensions after a default seed refresh"
            );
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.default_seed_ready(project).await {
            tracing::warn!(
                project,
                extension = extension.slug(),
                code = error.code,
                "default seed hook failed"
            );
        }
    }
}

/// Reconciles runtime state of enabled extensions after node roles change.
pub async fn reconcile_enabled_runtimes() {
    let enabled = match crate::db::extensions::enabled().await {
        Ok(enabled) => enabled,
        Err(_) => {
            tracing::warn!("could not read enabled extensions for runtime reconciliation");
            return;
        }
    };
    for extension in enabled.iter().filter_map(|slug| registry().find(slug)) {
        if let Err(error) = extension.reconcile_runtime().await {
            tracing::warn!(
                extension = extension.slug(),
                code = error.code,
                "extension runtime could not be reconciled"
            );
        }
    }
}

/// The refusal of a disabled extension's route or MCP tool.
pub fn disabled(slug: &str) -> crate::api::ApiError {
    crate::api::ApiError::conflict(
        "extension.disabled",
        format!("The {slug} extension is disabled."),
    )
}
