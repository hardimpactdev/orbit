//! Project Document folders, files and private S3 storage.

mod cleanup;
mod documents;
mod entries;
mod import;
mod s3;
mod storage;

use futures::future::BoxFuture;
use laravel::{container::Registrar, db::Migrations};
use orbit_extension::{
    Api, EncryptedColumn, EncryptedTable, Extension, HostResult, OfflineCommand, Registry,
    ToolInput,
};
use serde_json::json;

const SLUG: &str = "documents";

laravel::db::migrations!(fn documents_migrations = "database/migrations");

#[derive(Debug)]
struct Documents;

impl Extension for Documents {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Project Documents use private S3 storage configured on the Gateway."
    }

    fn offline_command(&self) -> Option<OfflineCommand> {
        Some(OfflineCommand {
            name: "import-documents",
            run: |db, args| Box::pin(import::run(db, args)),
        })
    }

    fn routes(&self, route: &mut Api<'_>) {
        const SHOW: &str = "project:document-storage:show";
        const UPDATE: &str = "project:document-storage:update";
        const PATH: &str = "/project-document-storage";

        documents::routes(route);

        route.get(SHOW, PATH, storage::show);
        route.tool_input(
            SHOW,
            ToolInput {
                path: &[],
                query: &[],
                body: None,
                schema: || json!({"type": "object", "properties": {}, "additionalProperties": false}),
            },
        );
        route.put(UPDATE, PATH, storage::update);
        route.tool_input(
            UPDATE,
            ToolInput {
                path: &[],
                query: &[],
                body: Some(&[]),
                schema: storage::update_schema,
            },
        );
    }

    fn services(&self, services: &mut Registrar) {
        services.singleton(|_| async {
            let client = s3::http_client().map_err(|_| {
                laravel::Error::msg("Could not initialize document storage HTTP client")
            })?;
            Ok(s3::ClientService(client))
        });
    }

    fn destroying_project(&self, project_id: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(cleanup::destroying_project(project_id))
    }

    fn reconcile_runtime(&self) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(cleanup::reconcile())
    }

    fn migrations(&self) -> Migrations {
        documents_migrations()
    }

    fn encrypted_tables(&self) -> &'static [EncryptedTable] {
        const {
            &[EncryptedTable::new(
                "project_document_storages",
                &[
                    EncryptedColumn::Text("access_key_id"),
                    EncryptedColumn::Text("secret_access_key"),
                ],
            )]
        }
    }
}

/// Adds Project Documents to the Gateway's extension registry.
pub fn register(registry: &mut Registry) {
    registry.register(Documents);
}
