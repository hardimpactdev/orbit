use laravel::db::Transaction;

/// Hub annotation screenshots (`db::annotation_assets`): at most one per annotation, its bytes in a file under
/// `<data_dir>/annotation-assets/` (`objects::screenshots`) and its metadata here.
///
/// `storage_key` is the file's path relative to that directory. `sha256`, `bytes`, `mime`, `width` and `height` are
/// what the store measured while the upload streamed, never what the client declared. The row goes with its
/// annotation; the file stays until the task archive purge removes it.
///
/// Hub backups hold this table but not the files, so after a SQLite-only restore a row can name a file that is gone.
/// The store answers such a row as unavailable and leaves the row as it is.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE annotation_assets (
            annotation_id INTEGER PRIMARY KEY REFERENCES annotations (id) ON DELETE CASCADE,
            storage_key TEXT NOT NULL UNIQUE,
            sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
            bytes INTEGER NOT NULL CHECK (bytes BETWEEN 1 AND 8388608),
            mime TEXT NOT NULL CHECK (mime IN ('image/png', 'image/jpeg', 'image/webp')),
            width INTEGER NOT NULL CHECK (width > 0),
            height INTEGER NOT NULL CHECK (height > 0),
            created_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
