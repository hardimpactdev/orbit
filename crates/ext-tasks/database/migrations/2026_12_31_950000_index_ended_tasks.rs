use laravel::db::Transaction;

/// Leads to the top-level tasks that ended in a span (`tasks_ended`), and to those that need a person, by how long they
/// wait (`tasks_attention`), for the Hub's Dashboard and `task:list`. A page of tasks also finds the repairs of a check on
/// their base branch without going through all there ever were (`task_main_repairs_check`).
///
/// Additive only: a Hub rolled back to the previous release keeps both up to date and reads neither.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE INDEX tasks_ended ON tasks (status, ended_at, id) WHERE parent_id IS NULL",
        "CREATE INDEX tasks_attention ON tasks (attention_since, id)
         WHERE parent_id IS NULL AND attention_reason IS NOT NULL",
        "CREATE INDEX task_main_repairs_check ON task_main_repairs (project_id, base_branch, check_name, finished_at)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
