//! Instance power: whether a development Instance is `awake` or `asleep` (instance:sleep, instance:wake and the Route's
//! wake handler). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE instances ADD COLUMN power TEXT NOT NULL DEFAULT 'awake'")
        .statement()
        .await?;
    Ok(())
}
