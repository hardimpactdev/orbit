//! The core `nodes` and `projects` keys the extension references, for the crate's own tests. The Gateway's
//! baseline creates the real tables.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("CREATE TABLE nodes (name TEXT PRIMARY KEY)")
        .statement()
        .await?;
    tx.query("CREATE TABLE projects (id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    Ok(())
}
