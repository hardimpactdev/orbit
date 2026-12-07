//! The AI Router setup: one row while the collector is set up, deleted by destroy. The management key, the client key
//! and the collector's read and control tokens are encrypted with `APP_KEY`. The ids are the core records setup
//! created, so destroy removes exactly those.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_setups (
        id                 INTEGER PRIMARY KEY CHECK (id = 1),
        node               TEXT NOT NULL,
        cache_connection   TEXT NOT NULL,
        router_url         TEXT NOT NULL,
        management_key     TEXT NOT NULL,
        client_key         TEXT,
        read_token         TEXT NOT NULL,
        control_token      TEXT NOT NULL,
        environment_digest TEXT,
        process_id         INTEGER,
        route_id           INTEGER,
        firewall_node      TEXT,
        firewall_rule_id   INTEGER,
        created_at         TEXT NOT NULL,
        updated_at         TEXT NOT NULL
    )",
    )
    .statement()
    .await?;
    Ok(())
}
