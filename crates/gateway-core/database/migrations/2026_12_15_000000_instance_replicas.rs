use laravel::db::Transaction;

/// A seed may be retaken at the very same commit. Record its revision separately from
/// the public version and retain the previous verification while an Operation is in flight.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE instances ADD COLUMN seed_revision INTEGER NOT NULL DEFAULT 0",
        // Deliberately independent of the source and intent lifetimes. Only a successful
        // cleanup receipt can discard a generation's exact plan and verification.
        "CREATE TABLE instance_replica_resources (
            generation TEXT NOT NULL,
            staging INTEGER NOT NULL CHECK (staging IN (0,1)),
            plan TEXT NOT NULL,
            identity TEXT,
            PRIMARY KEY (generation, staging)
        )",
        "CREATE TABLE instance_replicas (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            destination TEXT NOT NULL REFERENCES nodes(name) ON DELETE CASCADE ON UPDATE CASCADE,
            source_id INTEGER NOT NULL REFERENCES instances(id) ON DELETE CASCADE,
            source TEXT NOT NULL,
            cluster_id INTEGER NOT NULL REFERENCES clusters(id) ON DELETE CASCADE,
            enabled INTEGER NOT NULL CHECK (enabled IN (0,1)),
            intended_version TEXT NOT NULL,
            revision INTEGER NOT NULL,
            operation_id TEXT NOT NULL REFERENCES operations(id),
            verified_version TEXT,
            verified TEXT,
            invalid INTEGER NOT NULL DEFAULT 0,
            previous TEXT,
            PRIMARY KEY (project_id, destination)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
