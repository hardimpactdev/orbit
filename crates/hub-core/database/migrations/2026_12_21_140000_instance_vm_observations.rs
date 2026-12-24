use laravel::db::Transaction;

/// What a macOS node last observed over a VM's state link: the VM's IPv4 address (`instances.ip`) and whether its
/// Remote Control accepts viewers (`instances.remote_control`, `ready` or `not_ready`). Both stay `NULL` for an Instance
/// whose link never opened: Linux Instances, and clones created before the link.
///
/// Additive only: a Gateway rolled back to the previous release ignores the columns.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE instances ADD COLUMN ip TEXT")
        .statement()
        .await?;
    tx.query("ALTER TABLE instances ADD COLUMN remote_control TEXT")
        .statement()
        .await?;
    Ok(())
}
