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
        // What the authority issued, until a later one for the Route is proved.
        "CREATE TABLE issued_certificates (
            leaf_sha256 TEXT PRIMARY KEY,
            route_id INTEGER NOT NULL REFERENCES routes (id) ON DELETE CASCADE,
            hostname TEXT NOT NULL,
            chain TEXT NOT NULL,
            private_key TEXT /* Encrypted<String> */ NOT NULL,
            not_before TEXT NOT NULL,
            not_after TEXT NOT NULL
        )",
        "CREATE INDEX issued_certificates_route ON issued_certificates (route_id)",
        // What clients of a Route are to get once its issuer was chosen: this certificate, or without one the node's own. And the
        // node that proved it to them.
        "CREATE TABLE route_certificates (
            route_id INTEGER PRIMARY KEY REFERENCES routes (id) ON DELETE CASCADE,
            leaf_sha256 TEXT REFERENCES issued_certificates (leaf_sha256) ON DELETE CASCADE,
            served_by TEXT,
            error_code TEXT,
            retry_at TEXT
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
