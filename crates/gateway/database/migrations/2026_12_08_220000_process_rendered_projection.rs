//! Records the development-server projection (Route domains and dev-server presence) each development Instance
//! Process's unit was last rendered with, so a wake or start renders again a unit whose projection went stale while
//! it could not be rendered (asleep, or failed).

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE processes ADD COLUMN rendered_projection TEXT")
        .statement()
        .await?;
    Ok(())
}
