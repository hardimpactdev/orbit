use laravel::db::Transaction;

/// Hub-held General-thread filings: which Project a Conn thread is filed under, per Conn environment.
///
/// A thread id is unique only within its environment, so `(environment_id, thread_id)` is the key. The environment
/// may be an Instance's Conn Server (`conn_environments`) or a host Node's (`conn_node_environments`), so
/// `environment_id` references neither table; triggers drop an environment's filings when its record goes or its id
/// changes, and `conn:environment:unregister` drops them explicitly. A filing names its Project by id only, so a
/// rename never leaves a stale slug, and deleting the Project deletes its filings.
///
/// Additive only: a Hub rolled back to the previous release leaves the table and its triggers unused.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE project_thread_filings (
            environment_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            project_id INTEGER NOT NULL
                REFERENCES projects (id) ON DELETE CASCADE,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (environment_id, thread_id)
        )",
        "CREATE INDEX project_thread_filings_project_id ON project_thread_filings (project_id)",
        "CREATE TRIGGER conn_environments_delete_thread_filings AFTER DELETE ON conn_environments
         WHEN OLD.environment_id IS NOT NULL BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END",
        "CREATE TRIGGER conn_environments_reid_thread_filings AFTER UPDATE OF environment_id ON conn_environments
         WHEN OLD.environment_id IS NOT NULL AND OLD.environment_id IS NOT NEW.environment_id BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END",
        "CREATE TRIGGER conn_node_environments_delete_thread_filings AFTER DELETE ON conn_node_environments
         BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END",
        "CREATE TRIGGER conn_node_environments_reid_thread_filings AFTER UPDATE OF environment_id
         ON conn_node_environments WHEN OLD.environment_id IS NOT NEW.environment_id BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
