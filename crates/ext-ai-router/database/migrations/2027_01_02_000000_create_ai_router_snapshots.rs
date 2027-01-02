//! What the AI Router collector found last, with the operator's pins and released versions.
//!
//! The one row exists once the Hub has taken over the snapshot that an earlier release kept in NATS, or has confirmed that
//! there was none. `taken_over_at` says when. No row means that NATS may still hold pins, so nothing may answer for them.
//!
//! - `payload` is the snapshot's JSON with its model catalog. It is `NULL` before the first collection and after a destroy.
//! - `version` grows with every write, also with one that leaves the catalog as it is, such as a release under a pin. A
//!   write names the version it was made from, so of two at once none is lost.
//! - `last_catalog_revision` is the highest catalog revision ever stored. It outlives `payload`, because Conn Servers keep
//!   the catalog they have and refuse another one that is not newer.

use laravel::db::Transaction;

pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE ai_router_snapshots (
            id                    INTEGER PRIMARY KEY CHECK (id = 1),
            version               INTEGER NOT NULL DEFAULT 1,
            last_catalog_revision INTEGER NOT NULL DEFAULT 0 CHECK (last_catalog_revision >= 0),
            payload               TEXT,
            taken_over_at         TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}
