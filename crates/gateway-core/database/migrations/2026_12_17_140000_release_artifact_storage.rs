//! Singleton UpCloud S3 release artifact storage configuration and published artifact ledger.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE release_artifact_storage (
            id                           INTEGER PRIMARY KEY CHECK (id = 1),
            endpoint                     TEXT NOT NULL,
            region                       TEXT NOT NULL,
            bucket                       TEXT NOT NULL,
            access_key_id                TEXT NOT NULL /* Encrypted<String> */,
            secret_access_key_ciphertext TEXT NOT NULL /* Encrypted<String> */,
            max_releases_per_artifact    INTEGER NOT NULL DEFAULT 5 CHECK (max_releases_per_artifact >= 1),
            updated_at                   TEXT NOT NULL,
            updated_by_node              TEXT REFERENCES nodes (name) ON DELETE SET NULL
        )",
        "CREATE TABLE release_publications (
            id                   INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            artifact_key         TEXT NOT NULL,
            revision             TEXT NOT NULL,
            s3_prefix            TEXT NOT NULL,
            archive_filename     TEXT NOT NULL,
            archive_sha256       TEXT NOT NULL,
            archive_bytes        INTEGER NOT NULL CHECK (archive_bytes >= 0),
            signing_operation_id TEXT,
            published_at         TEXT NOT NULL,
            pruned_at            TEXT
        )",
        "CREATE UNIQUE INDEX release_publications_artifact_revision
            ON release_publications (artifact_key, revision)",
        "CREATE INDEX release_publications_active_order
            ON release_publications (artifact_key, published_at DESC, id DESC)
            WHERE pruned_at IS NULL",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
