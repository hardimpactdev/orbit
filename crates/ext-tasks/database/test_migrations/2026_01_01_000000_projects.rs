//! The core `nodes`, `counter_epoch`, `counters`, `projects`, `instances`, `instance_vm_templates`, `extension_switches` and pull request columns the
//! extension reads, and the AI Router's guard marker, for the crate's own tests. The Hub's baseline creates the real
//! tables.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in orbit_extension::testing::NODES {
        tx.query(statement).statement().await?;
    }
    for statement in [
        "CREATE TABLE counter_epoch (id INTEGER PRIMARY KEY, epoch TEXT NOT NULL)",
        "INSERT INTO counter_epoch (id, epoch) VALUES (1, '000000000000000000000000000000e1')",
        "CREATE TABLE counters (
            series TEXT NOT NULL, label_1 TEXT NOT NULL, label_2 TEXT NOT NULL, label_3 TEXT NOT NULL,
            value INTEGER NOT NULL, baseline_at TEXT NOT NULL, from_zero INTEGER NOT NULL,
            PRIMARY KEY (series, label_1, label_2, label_3)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    tx.query("CREATE TABLE extension_switches (slug TEXT PRIMARY KEY, enabled_at TEXT NOT NULL)")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE projects (
        id            INTEGER PRIMARY KEY,
        name          TEXT NOT NULL,
        slug          TEXT NOT NULL UNIQUE,
        code          TEXT NOT NULL UNIQUE,
        source_access TEXT NOT NULL,
        instructions  TEXT,
        root          TEXT,
        repository_identity TEXT UNIQUE
    )",
    )
    .statement()
    .await?;
    tx.query("CREATE TABLE project_nested_fleets (project_id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE instances (
        id              INTEGER PRIMARY KEY,
        project_id      INTEGER NOT NULL,
        node            TEXT NOT NULL DEFAULT '00000000-0000-4000-8000-000000000001',
        name            TEXT NOT NULL DEFAULT '',
        branch          TEXT,
        root            TEXT,
        status          TEXT NOT NULL DEFAULT 'active',
        kind            TEXT NOT NULL DEFAULT 'development',
        auto_deploy     INTEGER NOT NULL DEFAULT 0,
        power           TEXT NOT NULL DEFAULT 'awake',
        starting_commit TEXT
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE activities (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        command     TEXT NOT NULL,
        method      TEXT NOT NULL,
        http_status INTEGER,
        target_type TEXT,
        target_id   TEXT,
        created_at  TEXT NOT NULL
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
    tx.query("CREATE TABLE conn_environments (instance_id INTEGER PRIMARY KEY, environment_id TEXT UNIQUE)")
        .statement()
        .await?;
    tx.query("CREATE TABLE project_teardown_steps (project_id INTEGER NOT NULL)")
        .statement()
        .await?;
    tx.query("CREATE TABLE operations (id TEXT PRIMARY KEY, node TEXT, kind TEXT, status TEXT, params TEXT, created_at TEXT, finished_at TEXT, error_code TEXT)")
        .statement().await?;
    tx.query("CREATE TABLE capacity_reservations (operation_id TEXT, node TEXT)")
        .statement()
        .await?;
    tx.query("CREATE TABLE pr_sources (project_id INTEGER PRIMARY KEY, repository_id INTEGER NOT NULL, repository TEXT NOT NULL, merge_queue_error TEXT, merge_queue_refused_at TEXT)").statement().await?;
    tx.query(
        "CREATE TABLE pull_requests (
        project_id    INTEGER NOT NULL,
        repository_id INTEGER NOT NULL,
        number        INTEGER NOT NULL,
        url           TEXT NOT NULL,
        state         TEXT NOT NULL,
        is_draft      INTEGER NOT NULL DEFAULT 0,
        checks_state  TEXT,
        additions     INTEGER NOT NULL DEFAULT 0,
        deletions     INTEGER NOT NULL DEFAULT 0,
        created_at    TEXT NOT NULL DEFAULT '',
        synced_at     TEXT NOT NULL DEFAULT '',
        in_merge_queue    INTEGER,
        merge_queue_error TEXT,
        PRIMARY KEY (project_id, repository_id, number)
    )",
    )
    .statement()
    .await?;
    // Empty: the AI Router is not set up, so no task Instance needs a Hub-issued credential unless a test sets it up.
    tx.query("CREATE TABLE ai_router_setups (id INTEGER PRIMARY KEY, client_key TEXT)")
        .statement()
        .await?;
    tx.query("CREATE TABLE ai_router_guarded_instances (instance_id INTEGER PRIMARY KEY)")
        .statement()
        .await?;
    tx.query(
        "CREATE TABLE ai_router_instance_credentials (
        instance_id       INTEGER PRIMARY KEY,
        credential        TEXT,
        credential_sha256 TEXT UNIQUE,
        guarded           INTEGER NOT NULL DEFAULT 0,
        issued_at         TEXT,
        revoked_at        TEXT,
        updated_at        TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
