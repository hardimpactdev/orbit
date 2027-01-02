//! Since when each self-hosted runner is in its state (`ci:inventory`, chart `docs/flows/ci/inventory.mmd`).
//!
//! The Hub sees a runner only in a listing that GitHub answered, so a state begins with the read that first had it. A
//! runner is who its ID says: a new name changes nothing, and one that was registered anew is another runner.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, TimeDelta, Utc};

use super::{Result, sql, time, ts};

/// How long a removed runner is remembered, as long as a finished job that it ran ([`super::actions::RETENTION`]).
const REMEMBERED: TimeDelta = super::actions::RETENTION;

/// What a listing is of: an organization's installation or a repository, by GitHub's ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Listed {
    Organization(i64),
    Repository(i64),
}

impl Listed {
    const fn key(self) -> (&'static str, i64) {
        match self {
            Self::Organization(id) => ("organization", id),
            Self::Repository(id) => ("repository", id),
        }
    }

    fn parse(scope: &str, id: i64) -> Result<Self> {
        match scope {
            "organization" => Ok(Self::Organization(id)),
            "repository" => Ok(Self::Repository(id)),
            _ => Err(laravel::Error::msg(format!(
                "unknown runner scope {scope:?}"
            ))),
        }
    }
}

/// A runner as one listing had it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub id: i64,
    pub name: String,
    pub labels: Vec<String>,
    /// `online` or `offline`, as GitHub says it.
    pub status: String,
}

/// A runner as the Hub knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub listed: Listed,
    pub id: i64,
    pub name: String,
    pub labels: Vec<String>,
    pub status: String,
    /// When the Hub first saw it in this state.
    pub since: DateTime<Utc>,
    /// Whether the last whole listing still had it.
    pub registered: bool,
}

/// Keeps what GitHub answered at `read_at`. `whole` says that `runners` are all there are, so that every other one of
/// this listing was removed. A listing no newer than the last one kept changes nothing, so one answer counts once.
pub async fn record(
    listed: Listed,
    runners: &[Seen],
    whole: bool,
    read_at: DateTime<Utc>,
) -> Result<()> {
    let (scope, target) = listed.key();
    let at = ts(read_at);
    super::transaction(async |_| {
        let newer = sql(
            "INSERT INTO ci_runner_listings (scope, target_id, read_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (scope, target_id) DO UPDATE SET read_at = excluded.read_at
             WHERE excluded.read_at > read_at",
        )?
        .bind(scope)
        .bind(target)
        .bind(&at)
        .update()
        .await?;
        if newer == 0 {
            return Ok(());
        }
        for runner in runners {
            sql(
                "INSERT INTO ci_runners (scope, target_id, runner_id, name, labels, status, since)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (scope, target_id, runner_id) DO UPDATE SET
                    name = excluded.name, labels = excluded.labels, status = excluded.status,
                    since = CASE WHEN status = excluded.status AND gone_at IS NULL
                        THEN since ELSE excluded.since END,
                    gone_at = NULL",
            )?
            .bind(scope)
            .bind(target)
            .bind(runner.id)
            .bind(&runner.name)
            .bind(list(&runner.labels)?)
            .bind(&runner.status)
            .bind(&at)
            .update()
            .await?;
        }
        if whole {
            let ids: Vec<i64> = runners.iter().map(|runner| runner.id).collect();
            sql("UPDATE ci_runners SET gone_at = ?3
                 WHERE scope = ?1 AND target_id = ?2 AND gone_at IS NULL
                    AND runner_id NOT IN (SELECT value FROM json_each(?4))")?
            .bind(scope)
            .bind(target)
            .bind(&at)
            .bind(list(&ids)?)
            .update()
            .await?;
        }
        sql("DELETE FROM ci_runners WHERE scope = ?1 AND target_id = ?2 AND gone_at < ?3")?
            .bind(scope)
            .bind(target)
            .bind(ts(read_at - REMEMBERED))
            .update()
            .await?;
        Ok(())
    })
    .await
}

fn list<T: serde::Serialize>(items: &[T]) -> Result<String> {
    serde_json::to_string(items)
        .map_err(|error| laravel::Error::msg(format!("runner listing: {error}")))
}

/// When each listing was last answered: the time of its last good read.
pub async fn answered() -> Result<BTreeMap<Listed, DateTime<Utc>>> {
    sql("SELECT scope, target_id, read_at FROM ci_runner_listings")?
        .select()
        .await?
        .iter()
        .map(|row| {
            let listed = Listed::parse(&row.try_get::<String>(0)?, row.try_get(1)?)?;
            Ok((listed, time(row, 2)?))
        })
        .collect()
}

/// Every runner the Hub knows, also those that were removed in the last 30 days.
pub async fn known() -> Result<Vec<Known>> {
    sql(
        "SELECT scope, target_id, runner_id, name, labels, status, since, gone_at IS NULL
         FROM ci_runners ORDER BY runner_id, scope, target_id",
    )?
    .select()
    .await?
    .iter()
    .map(|row| {
        Ok(Known {
            listed: Listed::parse(&row.try_get::<String>(0)?, row.try_get(1)?)?,
            id: row.try_get(2)?,
            name: row.try_get(3)?,
            labels: super::json(row, 4)?,
            status: row.try_get(5)?,
            since: time(row, 6)?,
            registered: row.try_get(7)?,
        })
    })
    .collect()
}

/// The machines a runner can be on, each name with its platform. An iPad runs none.
pub async fn machines() -> Result<HashMap<String, String>> {
    sql("SELECT name, platform FROM nodes WHERE platform <> 'ipados'")?
        .select()
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORG: Listed = Listed::Organization(77);

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_797_000_000, 0).unwrap() + TimeDelta::minutes(minute)
    }

    fn seen(id: i64, name: &str, status: &str) -> Seen {
        Seen {
            id,
            name: name.into(),
            labels: vec!["orbit-linux".into()],
            status: status.into(),
        }
    }

    /// The runners still registered, as ID, name, state and the minute it began.
    async fn registered() -> Vec<(i64, String, String, i64)> {
        let known = known().await.unwrap().into_iter();
        known
            .filter(|one| one.registered)
            .map(|one| {
                let minute = (one.since - at(0)).num_minutes();
                (one.id, one.name, one.status, minute)
            })
            .collect()
    }

    fn row(id: i64, name: &str, status: &str, since: i64) -> (i64, String, String, i64) {
        (id, name.into(), status.into(), since)
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_state_begins_with_the_read_that_first_had_it() {
        let keep = async |status, minute| {
            record(ORG, &[seen(5, "sabre", status)], true, at(minute))
                .await
                .unwrap();
            registered().await
        };
        assert_eq!(keep("online", 1).await, [row(5, "sabre", "online", 1)]);
        assert_eq!(keep("online", 2).await, [row(5, "sabre", "online", 1)]);
        assert_eq!(keep("offline", 3).await, [row(5, "sabre", "offline", 3)]);
        assert_eq!(keep("offline", 9).await, [row(5, "sabre", "offline", 3)]);
        assert_eq!(keep("online", 10).await, [row(5, "sabre", "online", 10)]);
        // An answer that comes late, or twice, tells nothing new.
        assert_eq!(keep("offline", 10).await, [row(5, "sabre", "online", 10)]);
        assert_eq!(keep("offline", 4).await, [row(5, "sabre", "online", 10)]);
        assert_eq!(answered().await.unwrap()[&ORG], at(10));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_new_name_keeps_the_time_and_a_new_registration_does_not() {
        let keep = async |runners: &[Seen], whole, minute| {
            record(ORG, runners, whole, at(minute)).await.unwrap();
            registered().await
        };
        keep(&[seen(5, "sabre", "online")], true, 1).await;
        assert_eq!(
            keep(&[seen(5, "sabre-2", "online")], true, 2).await,
            [row(5, "sabre-2", "online", 1)]
        );
        // Registered anew: another ID with the same name.
        assert_eq!(
            keep(&[seen(6, "sabre-2", "online")], true, 3).await,
            [row(6, "sabre-2", "online", 3)]
        );
        // A listing that was cut short does not say that a runner is gone.
        assert_eq!(keep(&[], false, 4).await.len(), 1);
        assert!(keep(&[], true, 5).await.is_empty());
        assert_eq!(known().await.unwrap().len(), 2, "both are remembered");
        assert_eq!(
            keep(&[seen(6, "sabre-2", "online")], true, 6).await,
            [row(6, "sabre-2", "online", 6)],
            "it was away in between"
        );
        keep(&[], true, 7).await;
        keep(&[], true, 8 + 30 * 24 * 60).await;
        assert!(known().await.unwrap().is_empty(), "forgotten after 30 days");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_listing_speaks_of_its_own_runners_only() {
        let other = Listed::Repository(77);
        record(ORG, &[seen(5, "a", "online")], true, at(1))
            .await
            .unwrap();
        record(other, &[seen(6, "b", "offline")], true, at(2))
            .await
            .unwrap();
        record(ORG, &[], true, at(3)).await.unwrap();
        assert_eq!(registered().await, [row(6, "b", "offline", 2)]);
        assert_eq!(answered().await.unwrap()[&other], at(2));
    }
}
