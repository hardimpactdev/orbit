//! Per-Instance idle sleep settings and wake/sleep timestamps (ADR 0265):
//! - `never_sleep`: `NULL` follows the default (on when a PowerSync node service is attached), `1` keeps the Instance awake, `0` allows idle sleep.
//! - `last_woken_at`: last wake that counts as HTTP/lifecycle activity (HTTP wake, manual wake, deploy/rollback); schedule wakes do not advance it.
//! - `slept_at`: when the Instance entered `asleep`.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE instances ADD COLUMN never_sleep INTEGER",
        "ALTER TABLE instances ADD COLUMN last_woken_at TEXT",
        "ALTER TABLE instances ADD COLUMN slept_at TEXT",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
