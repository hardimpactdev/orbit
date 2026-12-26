//! The collected snapshot and its public catalog in the Hub's database. It takes the place of the NATS KV bucket once the
//! message bus serves the readers.
//!
//! A change is one transaction, and names the version of the snapshot it was made from: of two at once, one is refused
//! and none is lost.

use orbit_extension::{HostResult, Refusal};
use orbit_hub_core::db::{self, sql};

use crate::snapshot::{decode, unavailable};

/// A stored document and its version.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Versioned {
    /// Grows with every change of either document.
    pub version: i64,
    /// The document's JSON.
    pub payload: String,
}

fn failed(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "AI Router store");
    unavailable()
}

/// The snapshot and its catalog. Both are the JSON the readers get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(clippy::exhaustive_enums, reason = "the table holds these two")]
pub enum Document {
    /// Everything the collector found. It names accounts, so only the Hub reads it.
    Snapshot,
    /// The model families Conn may read.
    Catalog,
}

impl Document {
    const fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Catalog => "catalog",
        }
    }
}

async fn read(document: Document) -> laravel::Result<Option<Versioned>> {
    sql("SELECT version, payload FROM ai_router_documents WHERE name = ?1")?
        .bind(document.name())
        .select_one()
        .await?
        .map(|row| {
            Ok(Versioned {
                version: row.try_get(0)?,
                payload: row.try_get(1)?,
            })
        })
        .transpose()
}

async fn write(document: Document, payload: &str) -> laravel::Result<i64> {
    sql("INSERT INTO ai_router_documents (name, version, payload)
         VALUES (?1, (SELECT COALESCE(MAX(version), 0) + 1 FROM ai_router_documents), ?2)
         ON CONFLICT (name) DO UPDATE SET version = excluded.version, payload = excluded.payload
         RETURNING version")?
    .bind(document.name())
    .bind(payload)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("the AI Router document was not stored"))
}

/// The stored document.
///
/// # Errors
/// `ai_router.snapshot_unavailable` when the database fails.
pub async fn document(document: Document) -> HostResult<Option<Versioned>> {
    read(document).await.map_err(failed)
}

/// Stores a snapshot, and its catalog when that changed. `expected` is the version of the snapshot this one was made
/// from; none for the first.
///
/// # Errors
/// `ai_router.snapshot_changed` when another change came first, and `ai_router.snapshot_unavailable` for a payload that
/// is no snapshot or when the database fails. Then nothing changed.
pub async fn save_snapshot(payload: &str, expected: Option<i64>) -> HostResult<i64> {
    let snapshot = decode(payload.as_bytes())?;
    let catalog = serde_json::to_string(&snapshot.catalog).map_err(failed)?;
    let saved = db::transaction(async |_| {
        if read(Document::Snapshot).await?.map(|held| held.version) != expected {
            return Ok(None);
        }
        if read(Document::Catalog)
            .await?
            .is_none_or(|held| held.payload != catalog)
        {
            write(Document::Catalog, &catalog).await?;
        }
        write(Document::Snapshot, payload).await.map(Some)
    });
    saved.await.map_err(failed)?.ok_or_else(|| {
        Refusal::conflict(
            "ai_router.snapshot_changed",
            "The AI Router snapshot changed in the meantime.",
        )
    })
}

/// Forgets both documents.
///
/// # Errors
/// `ai_router.snapshot_unavailable` when the database fails.
pub async fn clear_snapshot() -> HostResult<()> {
    let clear = async { sql("DELETE FROM ai_router_documents")?.delete().await };
    clear.await.map(|_| ()).map_err(failed)
}

#[cfg(test)]
mod tests;
