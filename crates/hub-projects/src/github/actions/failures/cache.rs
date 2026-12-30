//! Immutable history only. A listing must answer later queries for different signatures and windows.
//! Project it down to the failed jobs before serialization. Never store runner metadata, logs or scopes.

use chrono::{TimeDelta, Utc};
use serde::{Serialize, de::DeserializeOwned};

use super::{Run, failure_log};
use crate::db;

pub(super) async fn prune() -> db::Result<()> {
    db::sql("DELETE FROM github_failure_history WHERE cached_at < ?1")?
        .bind((Utc::now() - TimeDelta::days(7)).timestamp())
        .statement()
        .await?;
    Ok(())
}

/// Job zero is the attempt listing. GitHub only returns positive job IDs.
pub(super) const LISTING: i64 = 0;

pub(super) async fn read<T: DeserializeOwned>(
    run: &Run,
    attempt: u32,
    job: i64,
) -> db::Result<Option<T>> {
    let row = db::sql(
        "SELECT payload FROM github_failure_history
         WHERE repository_id = ?1 AND run_id = ?2 AND attempt = ?3 AND job_id = ?4
           AND parser_version = ?5 AND head_sha = ?6",
    )?
    .bind(run.repository_id)
    .bind(run.id)
    .bind(attempt)
    .bind(job)
    .bind(failure_log::VERSION)
    .bind(&run.head_sha)
    .select_one()
    .await?;
    row.map(|row| {
        serde_json::from_str(&row.try_get::<String>(0)?)
            .map_err(|_| laravel::Error::msg("invalid failure history entry"))
    })
    .transpose()
}

pub(super) async fn store<T: Serialize>(
    run: &Run,
    attempt: u32,
    job: i64,
    value: &T,
) -> db::Result<()> {
    if !run.completed() || orbit_proto::instance_check::Commit::parse(&run.head_sha).is_none() {
        return Ok(());
    }
    let payload = serde_json::to_string(value)
        .map_err(|_| laravel::Error::msg("cannot encode failure history entry"))?;
    db::sql(
        "INSERT INTO github_failure_history
         (repository_id, run_id, attempt, job_id, parser_version, head_sha, payload, cached_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT DO NOTHING",
    )?
    .bind(run.repository_id)
    .bind(run.id)
    .bind(attempt)
    .bind(job)
    .bind(failure_log::VERSION)
    .bind(&run.head_sha)
    .bind(payload)
    .bind(Utc::now().timestamp())
    .statement()
    .await?;
    Ok(())
}
