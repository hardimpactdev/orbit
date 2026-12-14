use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE upcloud_settings (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            token TEXT NOT NULL /* Encrypted<String> */,
            manage INTEGER NOT NULL DEFAULT 0,
            generation TEXT NOT NULL,
            connection TEXT NOT NULL DEFAULT 'unverified'
        )",
        "CREATE TABLE upcloud_previews (
            node TEXT PRIMARY KEY REFERENCES nodes(name) ON DELETE CASCADE,
            nonce TEXT NOT NULL, expires INTEGER NOT NULL,
            profile TEXT NOT NULL, fingerprint TEXT NOT NULL
        )",
        "CREATE TABLE upcloud_firewalls (
            node TEXT PRIMARY KEY REFERENCES nodes(name) ON DELETE CASCADE,
            uuid TEXT NOT NULL UNIQUE,
            selection TEXT NOT NULL, profile TEXT NOT NULL,
            approvals TEXT NOT NULL, pending TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL, last_error TEXT, checked_at INTEGER,
            staged_hub TEXT, staged_at INTEGER, submitted_at INTEGER
        )",
        "CREATE TABLE upcloud_changes (
            id INTEGER PRIMARY KEY, node TEXT NOT NULL, uuid TEXT NOT NULL,
            recorded_at INTEGER NOT NULL,
            snapshot TEXT NOT NULL /* Encrypted<Value> */,
            attempts INTEGER NOT NULL DEFAULT 1, outcome TEXT NOT NULL
        )",
        "CREATE INDEX upcloud_changes_node ON upcloud_changes(node, id)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
