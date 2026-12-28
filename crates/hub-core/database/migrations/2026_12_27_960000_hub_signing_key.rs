use laravel::db::Transaction;

/// The Hub's ed25519 signing key (`crate::db::hub_key`): one row, its private half encrypted with `APP_KEY`. The Hub
/// makes the key when it first needs it. Additive: an earlier release ignores the table.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE hub_signing_key (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            public_key TEXT NOT NULL,
            private_key TEXT /* Encrypted<String> */ NOT NULL,
            created_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
