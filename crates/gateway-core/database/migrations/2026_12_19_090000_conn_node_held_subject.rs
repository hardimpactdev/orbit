use laravel::db::Transaction;

/// A host Node held session's subject (`conn_node_held_sessions.subject`, `orbit-held-<32 lowercase hex>`): the
/// Gateway chooses it before the serving node's Technician issues the session, so a retry after a lost reply issues
/// under the same subject (the Technician drops the earlier session first) and revocation finds it by subject. Rows
/// issued over HTTP before this column have none and keep their label lookup.
///
/// Additive only: a Gateway rolled back to the previous release ignores the column.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query("ALTER TABLE conn_node_held_sessions ADD COLUMN subject TEXT")
        .statement()
        .await?;
    tx.query(
        "CREATE UNIQUE INDEX conn_node_held_sessions_subject
         ON conn_node_held_sessions (subject) WHERE subject IS NOT NULL",
    )
    .statement()
    .await?;
    Ok(())
}
