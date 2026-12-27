use laravel::db::Transaction;

/// Why agent runs failed, and the automatic retry of a run that failed for a passing cause. Additive.
///
/// - `task_turn_failures`: one row per failed Conn run of a task, with its typed `reason` and the safe class and code
///   Conn gave. A new message on the same open `turn_failed` flag never changes it. `outcome` is `observed` until the
///   failure is decided, `waiting` while its retry waits, `retried` once that retry was claimed, `stopped` when it
///   flagged the task, or `settled` when the turn ended well all the same, as with a valid receipt. `retries` counts the
///   automatic retries its streak had spent. `recovered_at` is when that turn or a later one ended well. `attention_event_id` is the
///   `turn_failed` flag a stop raised; a retried run raises none. A flag from before this table names no run, so its
///   cause reads as unknown: nothing is guessed from its message.
/// - `task_retries.scheduled_run`: the failed run a `turn_failure` retry waits to continue. Null once the retry went out
///   or the streak stopped, while the row still counts the streak. No other kind uses it, and no row is added here, so a
///   task that is already held stays held.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_turn_failures (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            agent_id INTEGER NOT NULL,
            run_id TEXT NOT NULL,
            reason TEXT NOT NULL,
            error_class TEXT,
            error_code TEXT,
            retries INTEGER NOT NULL DEFAULT 0,
            outcome TEXT NOT NULL CHECK (outcome IN ('observed', 'waiting', 'retried', 'stopped', 'settled')),
            failed_at TEXT NOT NULL,
            recovered_at TEXT,
            attention_event_id INTEGER REFERENCES task_attention_events (id) ON DELETE SET NULL,
            UNIQUE (task_id, run_id)
        )",
        "CREATE INDEX task_turn_failures_failed ON task_turn_failures (failed_at)",
        "CREATE INDEX task_turn_failures_event ON task_turn_failures (attention_event_id)
         WHERE attention_event_id IS NOT NULL",
        "ALTER TABLE task_retries ADD COLUMN scheduled_run TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
