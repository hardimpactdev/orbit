use laravel::db::Transaction;

/// What the Actions observer keeps per source beyond its health (`ci.actions_observe`): the code of
/// the last read GitHub refused, and the first page recent discovery began with (its count and its
/// newest run), which a resumed scan compares before it calls a reconciliation complete.
///
/// Additive only: new nullable columns on `ci_actions_sources`, so a Hub rolled back to the previous
/// release reads the table as before.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE ci_actions_sources ADD COLUMN last_refusal_code TEXT",
        "ALTER TABLE ci_actions_sources ADD COLUMN discovery_total INTEGER
            CHECK (discovery_total IS NULL OR discovery_total >= 0)",
        "ALTER TABLE ci_actions_sources ADD COLUMN discovery_newest INTEGER",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
