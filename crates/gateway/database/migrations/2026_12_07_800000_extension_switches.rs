//! The extension switches: one row for each extension that is on. A new install has no rows, so every extension starts
//! off. Turning an extension off deletes its row and nothing else. Only an addition.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE extension_switches (
        slug       TEXT PRIMARY KEY,
        enabled_at TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
