//! Factory Project settings and repository-scoped GitHub App API calls.

pub mod github;
mod settings;

use futures::future::BoxFuture;
use laravel::db::Migrations;
use orbit_extension::{Extension, HostResult, Registry};
use serde_json::{Map, Value};

laravel::db::migrations!(fn factory_migrations = "database/migrations");

struct Factory;

impl Extension for Factory {
    fn slug(&self) -> &'static str {
        "factory"
    }

    fn description(&self) -> &'static str {
        "Factory: task PR auto-merge and Project maintenance settings."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["tasks"]
    }

    fn migrations(&self) -> Migrations {
        factory_migrations()
    }

    fn project_settings(&self) -> &'static [&'static str] {
        &[settings::AUTO_MERGE, settings::MAINTENANCE]
    }

    fn show_project_settings(&self, project: i64) -> BoxFuture<'_, HostResult<Map<String, Value>>> {
        Box::pin(async move { settings::show(project).await })
    }

    fn update_project_settings(
        &self,
        project: i64,
        changes: Map<String, Value>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move { settings::update(project, &changes).await })
    }

    fn destroying_project(&self, project: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move { settings::remove(project).await })
    }
}

/// Registers Factory with the Gateway.
pub fn register(registry: &mut Registry) {
    registry.register(Factory);
}
