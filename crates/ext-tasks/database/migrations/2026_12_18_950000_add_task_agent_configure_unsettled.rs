use laravel::db::Transaction;

/// Whether a `Configure` went out on an agent's thread with no accepted turn since. The Conn Server may have saved
/// that selection before it refused the send, so the thread's selection is unknown until a turn is accepted, and the
/// next request configures it again. Additive: an existing agent starts settled.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE task_agents ADD COLUMN configure_unsettled INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    Ok(())
}
