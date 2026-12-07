//! Stored `Idempotency-Key` receipts (`operation_idempotency_keys`): maps `(caller, scope, key)` to the
//! original Operation and request fingerprint across restarts. Keyed Operations are never pruned, so a stored
//! key never expires (Orbit ADR 0229). Only adds a table.

use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE operation_idempotency_keys (
        caller          TEXT NOT NULL,
        scope           TEXT NOT NULL,
        key             TEXT NOT NULL,
        fingerprint     TEXT NOT NULL,
        secret_verifier TEXT,
        operation_id    TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        created_at      TEXT NOT NULL,
        PRIMARY KEY (caller, scope, key)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX operation_idempotency_keys_caller_key
         ON operation_idempotency_keys (caller, key)",
    )
    .statement()
    .await?;
    Ok(())
}
