//! A Project's instructions: optional Markdown guidance for the agents that work on it. Only an
//! addition, so the previous Gateway still runs on the file.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE projects ADD COLUMN instructions TEXT")
        .statement()
        .await?;
    Ok(())
}
