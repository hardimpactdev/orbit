use laravel::db::Transaction;

/// The statements that add the capture metadata to one export table.
macro_rules! capture_metadata {
    ($table:literal) => {
        [
            concat!("ALTER TABLE ", $table, " ADD COLUMN envelope_version INTEGER NOT NULL DEFAULT 1"),
            concat!(
                "ALTER TABLE ",
                $table,
                " ADD COLUMN status TEXT NOT NULL DEFAULT 'complete' CHECK (status IN ('complete', 'incomplete'))"
            ),
            concat!("ALTER TABLE ", $table, " ADD COLUMN reason TEXT"),
            concat!(
                "ALTER TABLE ",
                $table,
                " ADD COLUMN omitted TEXT CHECK (omitted IS NULL OR json_valid(omitted))"
            ),
            capture_metadata!(@guard $table, "INSERT", "_metadata_insert"),
            capture_metadata!(@guard $table, "UPDATE", "_metadata_update"),
        ]
    };
    (@guard $table:literal, $event:literal, $suffix:literal) => {
        concat!(
            "CREATE TRIGGER ",
            $table,
            $suffix,
            " BEFORE ",
            $event,
            " ON ",
            $table,
            " WHEN NEW.envelope_version < 1 OR (NEW.status = 'incomplete' AND NEW.reason IS NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.export_metadata'); END"
        )
    };
}

/// The capture metadata of each temporary conversation export (`task:history`, ADR 0279).
///
/// Every row of `task_conversation_exports` and `task_conversation_child_exports` records the `task.history` envelope
/// version it was captured with (`envelope_version`), whether the capture holds every entry (`status`: `complete` or
/// `incomplete`, the vocabulary of the `task.history` RPC), why a partial or failed capture is incomplete (`reason`)
/// and a JSON description of what it left out (`omitted`). An incomplete row always names its reason.
///
/// No export has a production writer yet (Station's teardown capture, `4C-6`), so no existing row needs metadata; the
/// defaults describe an export of the first envelope version that holds everything. The archive guards of
/// `2026_12_18_950400` fire `BEFORE INSERT` and `BEFORE UPDATE` of any column, so they refuse a write of these columns
/// once the task is archived as they refuse any other; the triggers below only add the metadata checks SQLite cannot
/// add to an existing table.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let parent = capture_metadata!("task_conversation_exports");
    let child = capture_metadata!("task_conversation_child_exports");
    for statement in parent.into_iter().chain(child) {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
