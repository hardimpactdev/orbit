use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE factory_ci_places (
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            place INTEGER NOT NULL,
            project_id INTEGER REFERENCES projects (id),
            repository TEXT,
            runner TEXT UNIQUE,
            proof_copy TEXT UNIQUE,
            retiring INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (node, place),
            CHECK ((project_id IS NULL AND repository IS NULL AND runner IS NULL)
                OR (project_id IS NOT NULL AND repository IS NOT NULL AND runner IS NOT NULL))
        )",
    )
    .statement()
    .await?;
    Ok(())
}
