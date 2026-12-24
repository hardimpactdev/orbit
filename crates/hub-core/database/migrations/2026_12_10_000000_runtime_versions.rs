use laravel::db::Transaction;

/// The PHP and Bun minors a Project's Instances run, and each Instance's own override. A Project runs PHP 8.5 unless it
/// names another minor; `NULL` means it needs no PHP, or no Bun. An Instance's `NULL` takes its Project's minor.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE projects ADD COLUMN php_version TEXT DEFAULT '8.5'",
        "ALTER TABLE projects ADD COLUMN bun_version TEXT",
        "ALTER TABLE instances ADD COLUMN php_version TEXT",
        "ALTER TABLE instances ADD COLUMN bun_version TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
