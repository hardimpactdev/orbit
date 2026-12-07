//! The Gateway's tables the conn extension reads or references, reduced to the columns it uses. Tests only.

use laravel::db::AnyTransaction;

pub(crate) async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE nodes (name TEXT PRIMARY KEY)",
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT NOT NULL UNIQUE)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
