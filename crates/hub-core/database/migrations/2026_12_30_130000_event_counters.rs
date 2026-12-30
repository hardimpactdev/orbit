use laravel::db::Transaction;

/// The Hub's durable event counters (`db::counters`):
///
/// - `counter_epoch`: the one epoch that every counter belongs to, and when it started. This migration starts the first
///   one, and a database restore starts another one.
/// - `counter_labels`: the Operation kinds (`kind`) and the provider and model pairs (`model`) that have series of their own.
///   The first ones keep them for the whole epoch, and all later ones share `other`.
/// - `counters`: each series with its labels and its count, a duration in milliseconds. `baseline_at` is when it was
///   recorded, and `from_zero` whether it stood at zero then.
///
/// Nothing before this migration counts. What can count next stands at zero from here on: the results of each Project, the
/// tokens without a model, and the Operations that are open now, which include the release that brings this migration.
///
/// Additive only: a Hub rolled back to the previous release ignores all of it.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for sql in [
        "CREATE TABLE counter_epoch (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            epoch TEXT NOT NULL,
            started_at TEXT NOT NULL
        )",
        "CREATE TABLE counter_labels (
            family TEXT NOT NULL CHECK (family IN ('kind', 'model')),
            label_1 TEXT NOT NULL,
            label_2 TEXT NOT NULL,
            PRIMARY KEY (family, label_1, label_2)
        ) WITHOUT ROWID",
        "CREATE TABLE counters (
            series TEXT NOT NULL,
            label_1 TEXT NOT NULL,
            label_2 TEXT NOT NULL,
            label_3 TEXT NOT NULL,
            value INTEGER NOT NULL CHECK (value >= 0),
            baseline_at TEXT NOT NULL,
            from_zero INTEGER NOT NULL CHECK (from_zero IN (0, 1)),
            PRIMARY KEY (series, label_1, label_2, label_3)
        ) WITHOUT ROWID",
        "INSERT INTO counter_epoch (id, epoch, started_at)
         VALUES (1, lower(hex(randomblob(16))), strftime('%Y-%m-%d %H:%M:%f+00:00', 'now'))",
        "INSERT INTO counters
         SELECT s.column1, p.id, s.column2, '', 0, e.started_at, 1
         FROM counter_epoch e, projects p,
              (VALUES ('tasks', 'completed'), ('tasks', 'cancelled'), ('deploys', 'succeeded'), ('deploys', 'failed')) s",
        "INSERT INTO counters
         SELECT 'unattributed', s.column1, '', '', 0, e.started_at, 1
         FROM counter_epoch e, (VALUES ('input'), ('output'), ('other_input'), ('other_output')) s",
        "INSERT INTO counter_labels
         SELECT 'kind', kind, '' FROM operations WHERE status IN ('queued', 'running')
         GROUP BY kind ORDER BY min(rowid) LIMIT 128",
        "INSERT INTO counters
         SELECT DISTINCT 'operations', o.kind, o.node, s.column1, 0, e.started_at, 1
         FROM counter_epoch e, operations o JOIN counter_labels l ON l.label_1 = o.kind,
              (VALUES ('succeeded'), ('failed'), ('cancelled')) s
         WHERE o.status IN ('queued', 'running')",
        "INSERT INTO counters
         SELECT 'operation_ms', l.label_1, 'sum', '', 0, e.started_at, 1 FROM counter_epoch e, counter_labels l",
    ] {
        tx.query(sql).statement().await?;
    }
    Ok(())
}
