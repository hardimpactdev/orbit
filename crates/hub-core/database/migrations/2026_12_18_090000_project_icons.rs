use laravel::db::Transaction;

/// The Project's shared icon and its optimistic concurrency revision.
///
/// `icon` holds one of Conn's three icon write variants as JSON (`lucide`, `emoji` or
/// `monogram`), or `NULL` when the Project has none. `icon_revision` counts accepted icon
/// changes, clears included, so a stale client cannot overwrite a newer icon or revive a
/// cleared one. Both checks sit on their own column so an upgrade test can drop them.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE projects
         ADD COLUMN icon TEXT
         CHECK (icon IS NULL OR (json_valid(icon)
             AND json_extract(icon, '$.kind') IN ('lucide', 'emoji', 'monogram')))",
        "ALTER TABLE projects
         ADD COLUMN icon_revision INTEGER NOT NULL DEFAULT 0 CHECK (icon_revision >= 0)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
