//! `nodes.settings`: per-node [`orbit_proto::RoleSettings`] stored as JSON (`caddy_http_port`,
//! `caddy_https_port`, `instance_project`, `instance_pool`, `zfs_parent_dataset`, `zfs_arc_max`,
//! `mailpit_smtp_port`, `mailpit_ui_port`). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE nodes ADD COLUMN settings TEXT NOT NULL DEFAULT '{}'")
        .statement()
        .await?;
    Ok(())
}
