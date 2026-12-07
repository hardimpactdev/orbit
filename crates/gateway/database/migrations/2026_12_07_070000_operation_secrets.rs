//! The secrets a running Operation needs that no record holds yet, as Orbit's execution intent keeps them
//! (`DatabaseExecutionIntent.payload`, `encrypted:array`): a database user's password until the user is recorded, a
//! removed websocket app's secret until the nodes drop the app. The payload is encrypted with `APP_KEY`; the row goes
//! when its Operation ends, so a job that resumes after a Gateway restart reads its secret back from here.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE operation_secrets (
        operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
        payload   TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
