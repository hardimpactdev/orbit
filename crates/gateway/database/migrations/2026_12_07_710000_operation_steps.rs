//! The steps a running Operation finished, as Orbit keeps an Operation's state per step: a job that runs again after a
//! Gateway restart skips each step recorded here and reads back its result. node.add records its SSH bootstrap and
//! `node.setup`, so a resumed node.add neither logs in over SSH again nor issues a new NATS key. The rows go when the
//! Operation ends.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE operation_steps (
        operation TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        step      TEXT NOT NULL,
        result    TEXT NOT NULL,
        done_at   TEXT NOT NULL,
        PRIMARY KEY (operation, step)
    )",
    )
    .statement()
    .await?;
    Ok(())
}
