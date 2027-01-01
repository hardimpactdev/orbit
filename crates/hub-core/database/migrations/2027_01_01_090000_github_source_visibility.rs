use laravel::db::Transaction;

/// Whether each GitHub repository is public, as its last signed webhook told. Nothing is known at first.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE github_source_visibility (
            repository TEXT PRIMARY KEY COLLATE NOCASE,
            public INTEGER NOT NULL CHECK (public IN (0, 1)),
            updated_at TEXT NOT NULL
        ) WITHOUT ROWID",
    )
    .statement()
    .await?;
    Ok(())
}
