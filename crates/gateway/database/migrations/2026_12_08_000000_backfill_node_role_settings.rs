//! Backfills `nodes.settings` from each node's stored `node.add` Operation input for nodes
//! enrolled before `nodes.settings` existed (such as custom `http_port` / `https_port`), leaving
//! out fields equal to Orbit's defaults. Adds `nodes.settings_backfilled` so startup backfill
//! only processes nodes that have not yet been backfilled and never undoes an explicit clear via
//! `node:update`.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN settings_backfilled INTEGER NOT NULL DEFAULT 0")
        .statement()
        .await?;
    crate::db::node_settings::backfill_role_settings_tx(tx).await?;
    Ok(())
}
