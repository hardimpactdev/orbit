use laravel::db::Transaction;

/// Separates that a red CI repair was recorded, which keeps a head from getting a second one, from whether it counts
/// against the task's CI repair budget. Additive.
///
/// `task_feedback_fixups.ci_charge` is `none` until the repair's turn reached the implementer. `draft` counts until green
/// CI on a published head, and `ready` until a green rerun of the same head. Every row from before this column, or from a
/// Hub without it, counted for good, so `ready` is the default. Only `checks:` rows are counted.
pub(crate) const STATEMENT: &str = "ALTER TABLE task_feedback_fixups ADD COLUMN ci_charge TEXT NOT NULL DEFAULT 'ready' CHECK (ci_charge IN ('none', 'draft', 'ready'))";

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(STATEMENT).statement().await?;
    Ok(())
}
