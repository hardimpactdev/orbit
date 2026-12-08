//! Records whether `routes.published_vite` holds what Caddy last published. A Route published before that column
//! existed has it unknown, so the first Operation that changes its Instance's dev server converges Caddy and records it.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE routes ADD COLUMN published_vite_known INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    Ok(())
}
