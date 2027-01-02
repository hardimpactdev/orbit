//! The collected snapshot in the Hub's database, with the pins, the released versions and the model catalog in it.
//!
//! One row, which exists once the Hub has [taken over](crate::takeover) what an earlier release kept in NATS. Nothing here
//! waits for anything but the database, so it may run inside a transaction.

use laravel::db::Row;
use orbit_extension::{Host, HostResult, Refusal};

use crate::snapshot::{Snapshot, decode, encode, unavailable};

/// What a change starts from.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Base {
    /// Grows with every write.
    version: i64,
    /// The highest catalog revision ever stored, also before a destroy.
    pub(crate) floor: u64,
    /// The revision of the stored catalog. None without a snapshot.
    pub(crate) revision: Option<u64>,
}

#[derive(Debug)]
pub(crate) struct Held {
    pub(crate) base: Base,
    pub(crate) snapshot: Option<Snapshot>,
}

fn failed(_: laravel::Error) -> Refusal {
    // A failed statement can quote what was bound to it, and a snapshot names accounts.
    tracing::error!("the stored AI Router snapshot could not be read or written");
    unavailable()
}

/// Whether the Hub has taken over what NATS held. It never goes back.
pub(crate) async fn taken_over(host: &dyn Host) -> HostResult<bool> {
    host.database()?
        .query("SELECT EXISTS (SELECT 1 FROM ai_router_snapshots WHERE id = 1)")
        .scalar::<i64>()
        .await
        .map(|exists| exists == Some(1))
        .map_err(failed)
}

/// The stored snapshot. None until the takeover.
pub(crate) async fn load(host: &dyn Host) -> HostResult<Option<Held>> {
    let row = host
        .database()?
        .query(
            "SELECT version, last_catalog_revision, payload FROM ai_router_snapshots WHERE id = 1",
        )
        .select_one()
        .await
        .map_err(failed)?;
    row.as_ref().map(held).transpose()
}

fn held(row: &Row) -> HostResult<Held> {
    let floor: i64 = row.try_get(1).map_err(failed)?;
    let payload: Option<String> = row.try_get(2).map_err(failed)?;
    let snapshot = payload.map(|raw| decode(raw.as_bytes())).transpose()?;
    Ok(Held {
        base: Base {
            version: row.try_get(0).map_err(failed)?,
            floor: u64::try_from(floor).map_err(|_| unavailable())?,
            revision: snapshot.as_ref().map(|s| s.catalog.revision()),
        },
        snapshot,
    })
}

fn parts(snapshot: &Snapshot) -> HostResult<(String, i64)> {
    let payload = String::from_utf8(encode(snapshot)?).map_err(|_| unavailable())?;
    let revision = i64::try_from(snapshot.catalog.revision()).map_err(|_| unavailable())?;
    Ok((payload, revision))
}

/// Ends the takeover with what NATS held, in one statement. False if it had ended already, which changes nothing.
pub(crate) async fn take_over(host: &dyn Host, snapshot: Option<&Snapshot>) -> HostResult<bool> {
    let (payload, revision) = snapshot.map(parts).transpose()?.unzip();
    host.database()?
        .query(
            "INSERT INTO ai_router_snapshots (id, payload, last_catalog_revision, taken_over_at)
             VALUES (1, ?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(payload)
        .bind(revision.unwrap_or_default())
        .update()
        .await
        .map(|rows| rows > 0)
        .map_err(failed)
}

/// Stores a snapshot made from `base`. False if another write came first, which changes nothing.
pub(crate) async fn save(host: &dyn Host, base: &Base, snapshot: &Snapshot) -> HostResult<bool> {
    let (payload, revision) = parts(snapshot)?;
    host.database()?
        .query(
            "UPDATE ai_router_snapshots
             SET payload = ?1, last_catalog_revision = max(last_catalog_revision, ?2), version = version + 1
             WHERE id = 1 AND version = ?3",
        )
        .bind(payload)
        .bind(revision)
        .bind(base.version)
        .update()
        .await
        .map(|rows| rows > 0)
        .map_err(failed)
}

/// Forgets the snapshot with its pins and released versions, and keeps the rest of the row. Joins the caller's transaction.
pub(crate) async fn clear(host: &dyn Host) -> HostResult<()> {
    host.database()?
        .query("UPDATE ai_router_snapshots SET payload = NULL, version = version + 1 WHERE id = 1")
        .statement()
        .await
        .map_err(failed)?;
    Ok(())
}
