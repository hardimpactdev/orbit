use laravel::db::Transaction;

/// The one-time tokens a node enrolls on the message bus with (`db::bus_enrollments`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(crate::db::bus_enrollments::CREATE_TABLE)
        .statement()
        .await?;
    Ok(())
}
