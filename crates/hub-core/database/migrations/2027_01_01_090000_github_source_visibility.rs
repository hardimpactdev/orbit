use laravel::db::Transaction;

/// Which GitHub repositories are public, as their signed webhooks told. One without a row is protected. Nothing is known at
/// first, so a source counts as protected until GitHub sends the next webhook about it.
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
