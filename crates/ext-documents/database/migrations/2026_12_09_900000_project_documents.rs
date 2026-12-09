//! Project Document metadata and the Gateway's singleton private S3 configuration.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE project_document_storages (
            id                INTEGER PRIMARY KEY CHECK (id = 1),
            endpoint          TEXT NOT NULL,
            region            TEXT NOT NULL,
            bucket            TEXT NOT NULL,
            access_key_id     TEXT NOT NULL /* Encrypted<String> */,
            secret_access_key TEXT NOT NULL /* Encrypted<String> */,
            updated_at        TEXT NOT NULL
        )",
        "CREATE TABLE project_document_entries (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            project_id         INTEGER NOT NULL REFERENCES projects (id) ON DELETE RESTRICT,
            parent_id          INTEGER CHECK (parent_id != id),
            kind               TEXT NOT NULL CHECK (kind IN ('folder', 'file')),
            name               TEXT NOT NULL,
            revision           INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
            current_version_id INTEGER CHECK (kind = 'file' OR current_version_id IS NULL),
            archived_at        TEXT,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL,
            UNIQUE (project_id, id),
            FOREIGN KEY (project_id, parent_id) REFERENCES project_document_entries (project_id, id)
                DEFERRABLE INITIALLY DEFERRED,
            FOREIGN KEY (id, current_version_id) REFERENCES project_document_versions (entry_id, id)
                DEFERRABLE INITIALLY DEFERRED
        )",
        "CREATE UNIQUE INDEX project_document_sibling_names
            ON project_document_entries (project_id, coalesce(parent_id, 0), name)",
        "CREATE TABLE project_document_versions (
            id              INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            entry_id        INTEGER NOT NULL REFERENCES project_document_entries (id) ON DELETE CASCADE,
            number          INTEGER NOT NULL CHECK (number > 0),
            media_type      TEXT NOT NULL,
            size_bytes      INTEGER NOT NULL CHECK (size_bytes >= 0),
            sha256          TEXT NOT NULL,
            storage_key     TEXT NOT NULL UNIQUE,
            created_by_node TEXT REFERENCES nodes (name) ON DELETE SET NULL,
            created_at      TEXT NOT NULL,
            UNIQUE (entry_id, number),
            UNIQUE (entry_id, id)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
