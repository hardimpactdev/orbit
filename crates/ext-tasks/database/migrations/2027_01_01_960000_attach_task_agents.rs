use laravel::db::Transaction;

/// Which agent turns an owner hears about from Conn itself (`crate::deliveries`). Additive.
///
/// - `task_owner_turns` holds the turns the task's current owner was told. `agent` is where the turn runs, and `sequence`
///   the event that told it first. `attached` is set once the owner's Conn Server confirmed the run as a subagent of the
///   owner thread, and then stays. `finished` is set once the Hub told the turn's result itself, from the history it read
///   before the task instance went. `woken` is set once an event of the Hub woke the owner for the turn's end, as Conn had
///   not attached it. `ended` is how Conn said that a run ended which no prompt of the Hub started, and null for the Hub's
///   own turns. `last_run` is the run that had the turn's work at its end, and so its last reply, once Conn said so: a Conn
///   Server restart goes on with a turn in another run. A change of owner clears them all.
/// - `task_deliveries.turn_run` names the turn that the event tells, or whose result it brings. Such an event waits until
///   it is answered: no later one replaces it. `ended_run` is the run whose end the event reports. Both are null for every
///   other event, as for every one from before this migration.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE task_owner_turns (
             task_id  INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
             run_id   TEXT NOT NULL,
             agent    TEXT NOT NULL,
             sequence INTEGER NOT NULL,
             attached INTEGER NOT NULL DEFAULT 0,
             finished INTEGER NOT NULL DEFAULT 0,
             woken    INTEGER NOT NULL DEFAULT 0,
             ended    TEXT,
             last_run TEXT,
             PRIMARY KEY (task_id, run_id)
         )",
        "ALTER TABLE task_deliveries ADD COLUMN turn_run TEXT",
        "ALTER TABLE task_deliveries ADD COLUMN ended_run TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
