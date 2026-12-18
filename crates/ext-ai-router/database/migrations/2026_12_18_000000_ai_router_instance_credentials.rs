//! Per-Instance AI Router credentials the Hub issues at random, separate from the fleet-wide setup.
//!
//! A row with `revoked_at` set stays revoked until an explicit reissue; its credential is cleared. `guarded` is the
//! Hub's explicit tag that every model request of the container goes through its task guard; an untagged development
//! or feature Instance can use every model.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_instance_credentials (
            instance_id       INTEGER PRIMARY KEY,
            credential        TEXT /* Encrypted<String> */,
            credential_sha256 TEXT UNIQUE,
            guarded           INTEGER NOT NULL DEFAULT 0 CHECK (guarded IN (0, 1)),
            issued_at         TEXT,
            revoked_at        TEXT,
            updated_at        TEXT NOT NULL,
            CHECK ((credential IS NULL) = (credential_sha256 IS NULL)),
            CHECK (revoked_at IS NULL OR credential IS NULL)
        )",
    )
    .statement()
    .await?;
    Ok(())
}
