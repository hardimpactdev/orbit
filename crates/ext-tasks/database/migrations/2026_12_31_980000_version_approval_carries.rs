use laravel::db::Transaction;

/// Existing proofs stand. Older refusals may be reconsidered. A pushed head needs one
/// checkout sync before its first implementer turn, including after a Hub restart.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_approval_carries ADD COLUMN proof_version INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE task_approval_carries ADD COLUMN checkout_synced_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
