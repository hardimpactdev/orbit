use laravel::db::Transaction;

/// The plain-language attention or failure reason an agent holds, and its message: the same safe text the task's own
/// attention shows when the agent flagged it. Each agent keeps its own, so one agent's finished turn recomputes the
/// task's attention from the agents still waiting or failed instead of clearing it. Additive: an existing agent holds
/// none.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE task_agents ADD COLUMN attention_reason TEXT",
        "ALTER TABLE task_agents ADD COLUMN attention_message TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
