use laravel::db::Transaction;

/// Publicly trusted certificates of private Routes, and what the Hub needs to order them.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "CREATE TABLE acme_zones (
            zone TEXT PRIMARY KEY,
            provider TEXT NOT NULL CHECK (provider IN ('cloudflare')),
            zone_id TEXT NOT NULL,
            token TEXT /* Encrypted<String> */ NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE TABLE acme_accounts (
            directory TEXT PRIMARY KEY,
            credentials TEXT /* Encrypted<String> */ NOT NULL
        )",
        "CREATE TABLE route_certificates (
            route_id INTEGER PRIMARY KEY REFERENCES routes (id) ON DELETE CASCADE,
            hostname TEXT NOT NULL,
            enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
            chain TEXT NOT NULL,
            private_key TEXT /* Encrypted<String> */ NOT NULL,
            leaf_sha256 TEXT NOT NULL,
            not_before TEXT NOT NULL,
            not_after TEXT NOT NULL,
            served_by TEXT,
            error_code TEXT,
            retry_at TEXT
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
