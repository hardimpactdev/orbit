use laravel::db::Transaction;

/// Why the Factory merge queue last refused to admit the task's pull request, such as `tasks.pr_merge.ci_not_green`;
/// cleared once the pull request is queued. Additive: an existing task has none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE tasks ADD COLUMN admission_refusal TEXT")
        .statement()
        .await?;
    Ok(())
}
