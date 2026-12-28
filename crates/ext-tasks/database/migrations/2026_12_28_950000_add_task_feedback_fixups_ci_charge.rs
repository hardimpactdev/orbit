use laravel::db::Transaction;

/// Separates that a red CI repair was recorded, which keeps a head from getting a second one, from whether it counts
/// against the task's CI repair budget. Additive.
///
/// - `ci_charge` is `none` until the repair's turn reached the implementer. `draft` counts until green CI on a published
///   head, and `ready` until a green rerun of what failed. `recovered` counts no more. Every row from before this column,
///   or from a Hub without it, counted for good, so `ready` is the default. Only `checks:` rows are counted.
/// - `ci_eviction` marks the repair of a merge queue eviction, which no check of the head itself proves done. It keeps the
///   merge group's red checks, so a newer attempt of them can be told from the one that failed, or none when GitHub named
///   none.
pub(crate) const STATEMENTS: [&str; 2] = [
    "ALTER TABLE task_feedback_fixups ADD COLUMN ci_charge TEXT NOT NULL DEFAULT 'ready' CHECK (ci_charge IN ('none', 'draft', 'ready', 'recovered'))",
    "ALTER TABLE task_feedback_fixups ADD COLUMN ci_eviction TEXT",
];

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in STATEMENTS {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
