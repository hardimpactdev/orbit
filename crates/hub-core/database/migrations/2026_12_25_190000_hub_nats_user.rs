use laravel::db::Transaction;

/// How far the Hub's NATS user has rotated from `orbit-nats-user:gateway` to `orbit-nats-user:hub`
/// (`db::nats_user::Phase`). No row means it has not begun.
///
/// Additive only: a Hub rolled back to the previous release leaves the table unused and connects as the former user,
/// which its broker admits until `orbit-hub hub-rename confirm` retires it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE hub_nats_user (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            phase TEXT NOT NULL CHECK (phase IN ('legacy', 'admitted', 'active', 'retired')),
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
