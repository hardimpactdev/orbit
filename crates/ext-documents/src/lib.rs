//! Project Document storage configuration and the Gateway's private S3 client.

mod s3;
mod storage;

use laravel::db::Migrations;
use orbit_extension::{Api, EncryptedColumn, EncryptedTable, Extension, Registry, ToolInput};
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

    fn routes(&self, route: &mut Api<'_>) {
        const SHOW: &str = "project:document-storage:show";
        const UPDATE: &str = "project:document-storage:update";
        const PATH: &str = "/project-document-storage";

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
