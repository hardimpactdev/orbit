//! What a running Operation decided before it sent its first order, when that came from state the Gateway keeps only in
//! memory: a converge's plan per node, made from the nodes' state reports. A job that resumes after a Gateway restart
//! sends the same work under the same order ids, so the agent answers what already ran from its journal. Orbit persists
//! the observations a plan used before dispatch for the same reason. The row goes when its Operation ends.
//!
//! Only additions, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE operation_plans (
        operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
        plan      TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
