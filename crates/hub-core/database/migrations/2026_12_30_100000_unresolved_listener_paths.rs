use laravel::db::Transaction;

/// - `instance_unfinished_environments.side`: the side of the Instance, `web` or `worker`, whose websocket listener became
///   unresolved when Reverb moved (`db::held_paths::keep_listeners`). The row then holds no keys, only the paths to every
///   listener that the side may have. NULL is an environment that a failed change may have written.
///
/// Additive only: a Hub rolled back to the previous release reads such a row as an environment without keys, and keeps its paths.
/// One whose side that release settled goes with the next start of a release that knows it (`db::held_paths::end_left`).
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "ALTER TABLE instance_unfinished_environments ADD COLUMN side TEXT CHECK (side IN ('web', 'worker'))",
    )
    .statement()
    .await?;
    Ok(())
}
