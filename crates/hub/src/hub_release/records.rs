use std::{collections::HashSet, path::PathBuf};

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::{self, Result};

use super::{HUB_DOWNLOAD_UNAVAILABLE, KIND, Outcome, ResultRecord, automation};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Trigger {
    Deploy,
    Auto,
    Rollback,
}

impl Trigger {
    // Keep the journal readable by a retained Hub. The Operation records the auto trigger.
    fn journal_trigger(self) -> &'static str {
        match self {
            Self::Deploy | Self::Auto => "deploy",
            Self::Rollback => "rollback",
        }
    }
}

pub(crate) struct Record {
    pub id: i64,
    pub operation_id: Uuid,
    pub sha: String,
    pub trigger: Trigger,
    pub previous: String,
    pub restore_from: Option<PathBuf>,
    pub outcome: Outcome,
    pub snapshot: Option<PathBuf>,
    pub error_code: Option<String>,
    pub message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Record {
    /// The release ended before the switch because its binary could not be downloaded ([`HUB_DOWNLOAD_UNAVAILABLE`]).
    pub(super) fn download_unavailable(&self) -> bool {
        self.outcome == Outcome::Failed
            && self.error_code.as_deref() == Some(HUB_DOWNLOAD_UNAVAILABLE)
    }
}

const SELECT: &str = "SELECT id, operation_id, sha, trigger, previous, restore_from, outcome,
    snapshot, error_code, message, created_at, updated_at,
    (SELECT json_extract(params, '$.trigger') FROM operations WHERE id = hub_releases.operation_id)
    FROM hub_releases";

fn row(row: &Row) -> Result<Record> {
    let invalid = |field| laravel::Error::msg(format!("invalid stored Hub release {field}"));
    Ok(Record {
        id: row.try_get(0)?,
        operation_id: row
            .try_get::<String>(1)?
            .parse()
            .map_err(|_| invalid("operation"))?,
        sha: row.try_get(2)?,
        trigger: match row.try_get::<String>(3)?.as_str() {
            "deploy" if row.try_get::<Option<String>>(12)?.as_deref() == Some("auto") => {
                Trigger::Auto
            }
            "deploy" => Trigger::Deploy,
            "rollback" => Trigger::Rollback,
            _ => return Err(invalid("trigger")),
        },
        previous: row.try_get(4)?,
        restore_from: row.try_get::<Option<String>>(5)?.map(PathBuf::from),
        outcome: Outcome::parse(&row.try_get::<String>(6)?).ok_or_else(|| invalid("outcome"))?,
        snapshot: row.try_get::<Option<String>>(7)?.map(PathBuf::from),
        error_code: row.try_get(8)?,
        message: row.try_get(9)?,
        created_at: db::time(row, 10)?,
        updated_at: db::time(row, 11)?,
    })
}

pub(crate) struct Admission<'a> {
    pub commit: &'a str,
    pub trigger: Trigger,
    pub previous: &'a str,
    pub restore_from: Option<PathBuf>,
}

pub(crate) async fn admit(node: &str, input: Admission<'_>) -> Result<(db::Operation, Record)> {
    let op = crate::operations::record(
        node,
        KIND,
        serde_json::json!({
            "commit": input.commit,
            "trigger": input.trigger,
            "restore_database": input.restore_from.is_some(),
        }),
    )
    .await?;
    db::sql(
        "INSERT INTO hub_releases (operation_id, sha, trigger, previous, restore_from, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
    )?
    .bind(op.id.to_string())
    .bind(input.commit)
    .bind(input.trigger.journal_trigger())
    .bind(input.previous)
    .bind(input.restore_from.as_ref().map(|p| p.to_string_lossy().into_owned()))
    .bind(db::ts(op.created_at))
    .insert()
    .await?;
    let record = by_operation(op.id)
        .await?
        .ok_or_else(|| laravel::Error::msg("Hub release admission returned no record"))?;
    if input.trigger == Trigger::Rollback {
        automation::pause(node, &record, automation::PauseReason::Rollback).await?;
    }
    Ok((op, record))
}

fn sql(query: String) -> Result<laravel::db::Query<'static>> {
    Ok(laravel::db::default_connection()?.query(laravel::db::AssertSqlSafe(query)))
}

pub(crate) async fn active() -> Result<bool> {
    Ok(
        db::sql("SELECT 1 FROM hub_releases WHERE outcome IN ('queued', 'running')")?
            .select_one()
            .await?
            .is_some(),
    )
}

/// The one release that is queued or running (`hub_release_active`).
pub(super) async fn unfinished() -> Result<Option<Record>> {
    sql(format!("{SELECT} WHERE outcome IN ('queued', 'running')"))?
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// The commits whose last release failed. One that was only not downloaded stays a candidate.
pub(super) async fn failed_commits() -> Result<HashSet<String>> {
    db::sql(
        "SELECT sha FROM hub_releases WHERE id IN (SELECT MAX(id) FROM hub_releases GROUP BY sha)
        AND outcome IN ('failed', 'switched_back') AND error_code IS NOT ?1",
    )?
    .bind(HUB_DOWNLOAD_UNAVAILABLE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

pub(crate) async fn list() -> Result<Vec<Record>> {
    sql(format!("{SELECT} ORDER BY id DESC LIMIT 50"))?
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

/// How many of the newest releases in a row could not download their binary, counted up to `limit`, and when the last
/// one ended.
///
/// The count goes on across commits on purpose. A broken download says something about GitHub or the network, not about
/// the commit, so a newer commit would meet the same outage: with a count of its own, every merge during an outage would
/// start another round of downloads at once. Any release that got its binary ends the count, whatever became of it.
pub(super) async fn unavailable_downloads(limit: usize) -> Result<Option<(usize, DateTime<Utc>)>> {
    let newest = sql(format!("{SELECT} ORDER BY id DESC LIMIT ?1"))?
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .select()
        .await?
        .iter()
        .map(row)
        .collect::<Result<Vec<_>>>()?;
    let count = newest
        .iter()
        .take_while(|record| record.download_unavailable())
        .count();
    Ok(newest
        .first()
        .filter(|_| count > 0)
        .map(|record| (count, record.updated_at)))
}

pub(crate) async fn by_id(id: i64) -> Result<Option<Record>> {
    sql(format!("{SELECT} WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

pub(crate) async fn by_sha(prefix: &str) -> Result<Option<Record>> {
    sql(format!(
        "{SELECT} WHERE sha LIKE ?1 ORDER BY id DESC LIMIT 1"
    ))?
    .bind(format!("{prefix}%"))
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

pub(crate) async fn by_operation(id: Uuid) -> Result<Option<Record>> {
    sql(format!("{SELECT} WHERE operation_id = ?1"))?
        .bind(id.to_string())
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

pub(crate) async fn verified(sha: &str) -> Result<Option<Record>> {
    sql(format!(
        "{SELECT} WHERE sha = ?1 AND outcome = 'verified' ORDER BY id DESC LIMIT 1"
    ))?
    .bind(sha)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

pub(crate) async fn retained_order() -> Result<Vec<String>> {
    db::sql("SELECT sha FROM hub_releases WHERE outcome = 'verified' GROUP BY sha ORDER BY MAX(id) DESC")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

pub(super) async fn mark_running(id: Uuid) -> Result<()> {
    db::sql(
        "UPDATE hub_releases SET outcome = 'running', updated_at = ?2
         WHERE operation_id = ?1 AND outcome = 'queued'",
    )?
    .bind(id.to_string())
    .bind(db::ts(Utc::now()))
    .update()
    .await?;
    Ok(())
}

pub(crate) async fn finish(id: Uuid, result: &ResultRecord, now: DateTime<Utc>) -> Result<()> {
    db::sql(
        "UPDATE hub_releases SET outcome = ?2, snapshot = ?3, error_code = ?4, message = ?5, updated_at = ?6
         WHERE operation_id = ?1",
    )?
    .bind(id.to_string())
    .bind(result.outcome.as_str())
    .bind(result.snapshot.as_ref().map(|p| p.to_string_lossy().into_owned()))
    .bind(result.error_code.as_deref())
    .bind(result.message.as_deref())
    .bind(db::ts(now))
    .update()
    .await?;
    Ok(())
}
