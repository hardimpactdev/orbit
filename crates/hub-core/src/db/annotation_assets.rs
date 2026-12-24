//! Hub annotation screenshot metadata (`annotation_assets`): one row per annotation that has a screenshot. The bytes
//! live in a file the screenshot store owns ([`crate::objects::screenshots`]); a row names it by `storage_key`.
//!
//! Every read here goes through the annotation's owner, as `db::annotations` does: a row whose annotation another
//! thread owns, or that was removed, answers as no row.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;

use super::annotations::Owner;
use super::{Result, sql, time, ts};
use crate::objects::screenshots::Mime;

/// A stored screenshot's metadata. Never its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Asset {
    pub annotation_id: i64,
    /// The file's path under the store's directory. Internal: no API answer carries it.
    #[serde(skip)]
    pub storage_key: String,
    pub sha256: String,
    pub bytes: u64,
    pub mime: Mime,
    pub width: u32,
    pub height: u32,
    pub created_at: DateTime<Utc>,
}

fn row(r: &Row) -> Result<Asset> {
    let mime: String = r.try_get(4)?;
    let number = |i: usize| -> Result<i64> { r.try_get(i) };
    let narrow = |what: &str| laravel::Error::msg(format!("stored annotation asset {what}"));
    Ok(Asset {
        annotation_id: r.try_get(0)?,
        storage_key: r.try_get(1)?,
        sha256: r.try_get(2)?,
        bytes: u64::try_from(number(3)?).map_err(|_| narrow("size"))?,
        mime: Mime::parse(&mime).ok_or_else(|| narrow("type"))?,
        width: u32::try_from(number(5)?).map_err(|_| narrow("width"))?,
        height: u32::try_from(number(6)?).map_err(|_| narrow("height"))?,
        created_at: time(r, 7)?,
    })
}

/// Whether `owner` may attach a screenshot to an annotation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Owned,
    /// `owner` owns it, but it is bound to an archived Task (a parent or a subtask): its screenshot is purged and
    /// none is taken again.
    Archived,
    /// `owner` removed it: a tombstone holds its identity.
    Removed,
    /// No such annotation, or another thread owns it (or removed it).
    NotFound,
}

/// Where annotation `id` stands for `owner`.
pub async fn standing(id: i64, owner: &Owner) -> Result<Standing> {
    let live: Option<Option<i64>> = sql("SELECT task_id FROM annotations
         WHERE id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3")?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .scalar()
    .await?;
    if let Some(task_id) = live {
        return Ok(if super::annotations::task_archived(task_id).await? {
            Standing::Archived
        } else {
            Standing::Owned
        });
    }
    let removed: Option<i64> = sql("SELECT 1 FROM annotation_tombstones
         WHERE annotation_id = ?1 AND owner_environment_id = ?2 AND owner_thread_id = ?3")?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .scalar()
    .await?;
    Ok(if removed.is_some() {
        Standing::Removed
    } else {
        Standing::NotFound
    })
}

/// The screenshot of annotation `id`, if `owner` owns the annotation and it has one.
pub async fn get(id: i64, owner: &Owner) -> Result<Option<Asset>> {
    sql(
        "SELECT a.annotation_id, a.storage_key, a.sha256, a.bytes, a.mime, a.width, a.height, a.created_at
         FROM annotation_assets a JOIN annotations n ON n.id = a.annotation_id
         WHERE a.annotation_id = ?1 AND n.owner_environment_id = ?2 AND n.owner_thread_id = ?3",
    )?
    .bind(id)
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// The screenshots of every annotation `owner` owns, by annotation ID: what a list shows beside its rows.
pub async fn of_owner(owner: &Owner) -> Result<std::collections::BTreeMap<i64, Asset>> {
    sql(
        "SELECT a.annotation_id, a.storage_key, a.sha256, a.bytes, a.mime, a.width, a.height, a.created_at
         FROM annotation_assets a JOIN annotations n ON n.id = a.annotation_id
         WHERE n.owner_environment_id = ?1 AND n.owner_thread_id = ?2",
    )?
    .bind(&owner.environment_id)
    .bind(&owner.thread_id)
    .select()
    .await?
    .iter()
    .map(|r| row(r).map(|asset| (asset.annotation_id, asset)))
    .collect()
}

/// Records `asset`. The caller checked, in the same transaction, that the annotation stands and has no screenshot.
pub async fn insert(asset: &Asset) -> Result<()> {
    sql(
        "INSERT INTO annotation_assets (annotation_id, storage_key, sha256, bytes, mime, width, height, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .bind(asset.annotation_id)
    .bind(&asset.storage_key)
    .bind(&asset.sha256)
    .bind(i64::try_from(asset.bytes).map_err(|_| laravel::Error::msg("asset size"))?)
    .bind(asset.mime.as_str())
    .bind(i64::from(asset.width))
    .bind(i64::from(asset.height))
    .bind(ts(asset.created_at))
    .statement()
    .await?;
    Ok(())
}
