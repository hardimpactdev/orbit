//! Each Schedule's last run, as the node reports it when the run's service ends (Orbit's `last_run_at` and
//! `last_run_status`), with the exit status and the timer's state after the run. Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE schedules ADD COLUMN last_run_at TEXT",
        "ALTER TABLE schedules ADD COLUMN last_run_status TEXT",
        "ALTER TABLE schedules ADD COLUMN last_run_exit_code INTEGER",
        "ALTER TABLE schedules ADD COLUMN timer_state TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
