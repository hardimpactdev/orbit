//! Keep object keys until S3 confirms deletion. Project removal records them in its own transaction.

use futures::{StreamExt as _, stream};
use laravel::{
    container,
    db::{self, Connection},
};
use orbit_extension::{Host, HostResult};

use crate::{
    entries::{database_error, timestamp},
    s3::{ClientService, S3},
    storage::{Config, LOCK_KEY},
};

pub(super) async fn reserve(db: &Connection, key: &str) -> HostResult<()> {
    db.query("INSERT INTO project_document_cleanup (storage_key, created_at) VALUES (?1, ?2)")
        .bind(key)
        .bind(timestamp())
        .insert()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(super) async fn forget(db: &Connection, key: &str) -> HostResult<()> {
    db.query("DELETE FROM project_document_cleanup WHERE storage_key = ?1")
        .bind(key)
        .delete()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(super) async fn destroying_project(project: i64) -> HostResult<()> {
    let db = db::default_connection().map_err(database_error)?;
    let pending = db
        .query(
            "INSERT INTO project_document_cleanup (storage_key, created_at)
                SELECT v.storage_key, ?2 FROM project_document_versions v
                JOIN project_document_entries e ON e.id = v.entry_id WHERE e.project_id = ?1",
        )
        .bind(project)
        .bind(timestamp())
        .update()
        .await
        .map_err(database_error)?;
    db.query("DELETE FROM project_document_entries WHERE project_id = ?1")
        .bind(project)
        .delete()
        .await
        .map_err(database_error)?;
    if pending > 0 {
        db::after_commit(|| async {
            // The Project is already gone. A failed S3 request stays queued for reconciliation.
            let _ = reconcile().await;
            Ok(())
        })
        .await
        .map_err(database_error)?;
    }
    Ok(())
}

pub(super) async fn reconcile() -> HostResult<()> {
    let host = container::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    let _lock = host.try_lock(super::SLUG, LOCK_KEY)?;
    let http = container::resolve::<ClientService>()
        .await
        .map_err(database_error)?;
    reconcile_locked(&host.database()?, &http.0).await
}

pub(super) async fn reconcile_locked(db: &Connection, http: &reqwest::Client) -> HostResult<()> {
    let cleanup = drain(db, http).await;
    cleanup.and(crate::documents::reindex(db, http).await)
}

// The caller holds the storage lock, so no upload is using a queued key and the bucket stays fixed.
pub(super) async fn drain(db: &Connection, http: &reqwest::Client) -> HostResult<()> {
    let rows = db
        .query("SELECT storage_key FROM project_document_cleanup ORDER BY created_at")
        .select()
        .await
        .map_err(database_error)?;
    let keys = rows
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect::<HostResult<Vec<_>>>()?;
    drain_keys(db, http, keys).await
}

// The caller holds the lock and has committed these exact keys to the cleanup queue.
pub(super) async fn drain_keys(
    db: &Connection,
    http: &reqwest::Client,
    keys: Vec<String>,
) -> HostResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let config = Config::load(db).await?;
    let s3 = config.s3(http);
    let s3 = &s3;
    let mut deletions = stream::iter(
        keys.into_iter()
            .map(|key| async move { remove(db, s3, &key).await }),
    )
    .buffer_unordered(8);
    let mut result = Ok(());
    while let Some(deletion) = deletions.next().await {
        result = result.and(deletion);
    }
    result
}

pub(super) async fn remove(db: &Connection, s3: &S3<'_>, key: &str) -> HostResult<()> {
    s3.delete(key).await.map_err(crate::documents::body_error)?;
    forget(db, key).await
}
