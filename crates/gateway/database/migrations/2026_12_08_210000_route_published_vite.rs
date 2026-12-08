//! Records the dev-server upstream (`vite_upstream`) Caddy last published for each Route, so an Operation that changes
//! an Instance's dev server converges Caddy whenever what Caddy serves differs from what the Instance runs, even when
//! an earlier converge failed.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE routes ADD COLUMN published_vite TEXT")
        .statement()
        .await?;
    Ok(())
}
