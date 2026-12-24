use laravel::db::Transaction;

/// The `VMPal` template a macOS Instance is cloned from. A Linux Instance has no row, so every existing row stays as it is.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE instance_vm_templates (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            template    TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
