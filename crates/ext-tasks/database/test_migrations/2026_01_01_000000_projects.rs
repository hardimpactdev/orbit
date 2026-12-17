//! The core `projects`, `instances` and `instance_vm_templates` columns the extension reads, for the crate's own tests. The Gateway's baseline
//! creates the real tables.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE projects (
        id            INTEGER PRIMARY KEY,
        name          TEXT NOT NULL,
        slug          TEXT NOT NULL UNIQUE,
        code          TEXT NOT NULL UNIQUE,
        source_access TEXT NOT NULL,
        instructions  TEXT,
        root          TEXT
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE instances (
        id              INTEGER PRIMARY KEY,
        project_id      INTEGER NOT NULL,
        node            TEXT NOT NULL DEFAULT 'linux-1',
        branch          TEXT,
        root            TEXT,
        starting_commit TEXT
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE instance_vm_templates (
        instance_id INTEGER PRIMARY KEY,
        template    TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
