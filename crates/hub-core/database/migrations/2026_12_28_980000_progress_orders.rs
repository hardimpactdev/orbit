use laravel::db::Transaction;

/// The orders that reported a phase of an Operation, a JSON list with the newest last (`operations::progress`). A report that
/// comes again late says which order it is of, and so whether the phase went on since.
///
/// Additive only: a row from before has none, and a Hub rolled back to the previous release ignores it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE operation_progress ADD COLUMN orders TEXT")
        .statement()
        .await?;
    Ok(())
}
