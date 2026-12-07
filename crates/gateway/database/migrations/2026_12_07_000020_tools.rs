//! Tools: optional packages the Gateway manages per node, the signed apt repositories they come from, the agent Tool
//! every node has, and the Tool a Process runs (`processes.tool_id`). Only adds.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE apt_repositories (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        node       TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        name       TEXT NOT NULL,
        definition TEXT NOT NULL,
        auth       TEXT,
        status     TEXT NOT NULL,
        error_code TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (node, name)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE tools (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        node              TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        manager           TEXT NOT NULL,
        package           TEXT NOT NULL,
        desired_version   TEXT,
        apt_repository_id INTEGER REFERENCES apt_repositories (id),
        release           TEXT,
        status            TEXT NOT NULL,
        installed_version TEXT,
        failed_operation  TEXT,
        error_code        TEXT,
        owned             INTEGER NOT NULL DEFAULT 0,
        created_at        TEXT NOT NULL,
        updated_at        TEXT NOT NULL,
        UNIQUE (node, manager, package)
    )",
    )
    .statement()
    .await?;
    // Every node has the agent Tool; nodes added before this migration get theirs here.
    tx.query(
        "INSERT INTO tools (node, manager, package, status, installed_version, owned, created_at, updated_at)
         SELECT name, 'agent', 'orbit-agent', 'installed', NULL, 1, created_at, created_at FROM nodes",
    )
    .statement()
    .await?;
    tx.query(
        "ALTER TABLE processes ADD COLUMN tool_id INTEGER REFERENCES tools (id) ON DELETE SET NULL",
    )
    .statement()
    .await?;
    Ok(())
}
