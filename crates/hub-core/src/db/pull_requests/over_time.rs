//! What happened to pull requests over time (`insights:pull-requests`), from the rows that the list shows.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_extension::insights::RepositoryName;
use orbit_proto::dashboard::Period;

use super::SourceState;
use crate::db::{Result, opt_time, sql, time};

/// A Project with a connected repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    pub project_id: i64,
    pub slug: String,
    pub name: String,
    /// As `owner/name`.
    pub repository: String,
    /// Every name that it had while the Hub read it for the Project, and when.
    pub names: Vec<RepositoryName>,
    pub reading: Reading,
}

/// How the Hub reads a connected repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// Its pull requests are stored.
    Stored {
        /// What happened before is known only in part.
        since: DateTime<Utc>,
        /// The last time that all of them were read.
        last: Option<DateTime<Utc>>,
        state: SourceState,
        /// Whether GitHub left pull requests out of an answer since then, or refused a whole list.
        withheld: bool,
    },
    /// GitHub ended the access, so nothing of it is stored. It was read completely at `last`.
    Refused { last: Option<DateTime<Utc>> },
    /// GitHub's rate limit met the read that would have stored it first. It can have been read at `last` before its access ended.
    RateLimited { last: Option<DateTime<Utc>> },
    /// It was never read.
    Never,
}

/// The connected repositories of `projects`, by the name of the Project. One whose Project gets its source in another way now is
/// there for as long as the list shows its pull requests.
pub async fn connected(projects: &[i64]) -> Result<Vec<Connected>> {
    let rows = sql(
        "SELECT p.id, p.slug, p.name, coalesce(s.repository, substr(p.repository_identity, 12)),
                coalesce(s.connected_at, s.updated_at), coalesce(s.last_reconciled_at, r.last_reconciled_at), s.state,
                s.withheld OR s.merge_queue_error IS NOT NULL, r.state
         FROM json_each(?1) own JOIN projects p ON p.id = own.value
         LEFT JOIN pr_sources s ON s.project_id = p.id
         LEFT JOIN pr_unread r ON r.project_id = p.id
         WHERE s.project_id IS NOT NULL
            OR (p.source_access = 'github_app' AND p.repository_identity LIKE 'github.com/%')
         ORDER BY p.name COLLATE NOCASE, p.id",
    )?
    .bind(ids(projects)?)
    .select()
    .await?;
    let mut found = rows.iter().map(connected_row).collect::<Result<Vec<_>>>()?;
    let mut names = names(projects).await?;
    for one in &mut found {
        one.names = names.remove(&one.project_id).unwrap_or_default();
    }
    Ok(found)
}

/// The names of the repositories that `projects` have now. Another repository can have had a name before or after.
async fn names(projects: &[i64]) -> Result<BTreeMap<i64, Vec<RepositoryName>>> {
    let rows = sql(
        "SELECT n.project_id, n.name, iif(n.turn > 1, n.since, NULL), n.until
         FROM (SELECT *, row_number() OVER turns AS turn, lead(since) OVER turns AS until FROM pr_source_names
               WHERE project_id IN (SELECT value FROM json_each(?1))
               WINDOW turns AS (PARTITION BY project_id, name ORDER BY since)) n
         JOIN pr_sources s ON s.project_id = n.project_id AND s.repository_id = n.repository_id",
    )?
    .bind(ids(projects)?)
    .select()
    .await?;
    let mut names: BTreeMap<i64, Vec<RepositoryName>> = BTreeMap::new();
    for row in &rows {
        names
            .entry(row.try_get(0)?)
            .or_default()
            .push(RepositoryName {
                name: row.try_get(1)?,
                from: opt_time(row, 2)?,
                until: opt_time(row, 3)?,
            });
    }
    Ok(names)
}

fn connected_row(row: &Row) -> Result<Connected> {
    let last = opt_time(row, 5)?;
    let reading = match row.try_get::<Option<String>>(6)? {
        Some(state) => Reading::Stored {
            since: time(row, 4)?,
            last,
            state: SourceState::parse(&state)?,
            withheld: row.try_get(7)?,
        },
        None => match row.try_get::<Option<String>>(8)?.as_deref() {
            Some("rate_limited") => Reading::RateLimited { last },
            Some(_) => Reading::Refused { last },
            None => Reading::Never,
        },
    };
    Ok(Connected {
        project_id: row.try_get(0)?,
        slug: row.try_get(1)?,
        name: row.try_get(2)?,
        repository: row.try_get(3)?,
        names: Vec::new(),
        reading,
    })
}

/// What happened to the pull requests of one Project in one place of the two windows of a period.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Happened {
    /// How many were opened.
    pub opened: usize,
    /// How many were merged or closed.
    pub ended: usize,
    /// How many seconds each merged one of these took from its opening.
    pub merged: Vec<i64>,
}

/// A bucket, counted from the start of the previous window, and whether it is the rest of it that no window has: what comes after
/// the previous window ended within its last bucket, or after the current one ended.
pub type Place = (usize, bool);

/// The pull requests of one Project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// How many are open now, as the list has them.
    pub open: usize,
    pub happened: BTreeMap<Place, Happened>,
}

/// The pull requests of `projects` in the two windows of `period` up to `end`, and what happened since. What happened before a
/// repository was connected is left out. All of it is one statement, so the numbers belong to one moment.
pub async fn history(
    projects: &[i64],
    period: Period,
    end: DateTime<Utc>,
) -> Result<BTreeMap<i64, History>> {
    let (previous, current) = (period.previous(end), period.current(end));
    // GitHub's times are whole seconds in UTC and sort as text.
    let rows = sql(
        "WITH source AS MATERIALIZED (
             SELECT s.project_id AS id,
                    max(?2, strftime('%Y-%m-%dT%H:%M:%SZ', coalesce(s.connected_at, s.updated_at))) AS since
             FROM json_each(?1) own JOIN pr_sources s ON s.project_id = own.value
         ), happened AS (
             SELECT s.id, unixepoch(q.created_at) - unixepoch(?2) AS at, 1 AS opened, 0 AS ended, NULL AS took
             FROM source s CROSS JOIN pull_requests q INDEXED BY pull_requests_opened
                  ON q.project_id = s.id AND q.created_at >= s.since
             UNION ALL
             SELECT s.id, unixepoch(coalesce(q.merged_at, q.closed_at, q.updated_at)) - unixepoch(?2), 0, 1,
                    max(unixepoch(q.merged_at) - unixepoch(q.created_at), 0)
             FROM source s CROSS JOIN pull_requests q INDEXED BY pull_requests_ended
                  ON q.project_id = s.id AND coalesce(q.merged_at, q.closed_at, q.updated_at) >= s.since
             WHERE q.state <> 'open'
         )
         SELECT id, at / ?3, at % ?4 >= ?5, sum(opened), sum(ended),
                json_group_array(took) FILTER (WHERE took IS NOT NULL)
         FROM happened GROUP BY 1, 2, 3
         UNION ALL
         SELECT s.id, NULL, 0, count(*), 0, '[]'
         FROM pull_requests q INDEXED BY pull_requests_state_order CROSS JOIN source s ON s.id = q.project_id
         WHERE q.state = 'open' GROUP BY s.id",
    )?
    .bind(ids(projects)?)
    .bind(previous.start.format("%FT%TZ").to_string())
    .bind(period.bucket().num_seconds())
    .bind(period.length().num_seconds())
    .bind((current.end - current.start).num_seconds())
    .select()
    .await?;
    let mut all: BTreeMap<i64, History> = BTreeMap::new();
    for row in &rows {
        let own = all.entry(row.try_get(0)?).or_default();
        let count = |at| -> Result<usize> {
            usize::try_from(row.try_get::<i64>(at)?)
                .map_err(|_| laravel::Error::msg("a count of pull requests is negative"))
        };
        let Some(bucket) = row.try_get::<Option<i64>>(1)? else {
            own.open = count(3)?;
            continue;
        };
        let bucket = usize::try_from(bucket)
            .map_err(|_| laravel::Error::msg("a pull request is from before its window"))?;
        let merged = serde_json::from_str(&row.try_get::<String>(5)?)
            .map_err(|error| laravel::Error::msg(format!("the times of merges: {error}")))?;
        let happened = Happened {
            opened: count(3)?,
            ended: count(4)?,
            merged,
        };
        own.happened.insert((bucket, row.try_get(2)?), happened);
    }
    Ok(all)
}

fn ids(projects: &[i64]) -> Result<String> {
    serde_json::to_string(projects)
        .map_err(|error| laravel::Error::msg(format!("encode the Projects: {error}")))
}

#[cfg(test)]
mod tests {
    use laravel::crypt::{Cipher, Encrypter};
    use laravel::db::{__Migration, Migrations};
    use laravel_database::db::migrations::{MigrationsInternals as _, Migrator};

    use super::*;

    const MIGRATION: &str = "2027_01_01_130000_pull_requests_over_time";

    async fn migrate(keep: impl Fn(&str) -> bool) -> Result<()> {
        let all = crate::app::migrations();
        let kept = all.by_name().into_iter().filter(|(name, _)| keep(name));
        let kept: Vec<__Migration> = kept.map(|(_, migration)| *migration).collect();
        Migrator {
            connection: laravel::db::default_connection()?,
            migrations: &Migrations::__new(0, false, kept),
        }
        .migrate(|_| {})
        .await
        .map(drop)
    }

    /// A source from before the Hub recorded it is known since the oldest read on record, however old its Project and its pull
    /// requests are. One of a repository that its Project no longer has goes, and one that GitHub renamed stays.
    #[test]
    fn an_existing_source_is_known_since_its_oldest_read() {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let app = crate::testing::file_builder(&dir.path().join("hub.db"), &key, agent).create();
        laravel::testing::__run(app.scope(async || {
            migrate(|name| name < MIGRATION).await.unwrap();
            for statement in [
                // 5 and 6 have another repository than their source: 5 changed after the last read of that, and 6 before.
                "INSERT INTO projects (id, name, slug, code, type, source_access, repository_identity, created_at, updated_at)
                 SELECT value, 'p' || value, 'p' || value, 'p' || value, 'laravel', 'github_app',
                        'github.com/' || iif(value < 5, 'Acme/p', 'acme/other') || value, '2026-11-01 00:00:00+00:00',
                        iif(value = 5, '2026-12-30 10:05:00+00:00', '2026-12-30 09:00:00+00:00')
                 FROM json_each('[1, 2, 3, 4, 5, 6]')",
                "INSERT INTO pr_sources (project_id, installation_id, repository_id, repository, state, last_reconciled_at, updated_at)
                 SELECT id, 1, id, 'acme/' || slug, 'current', iif(id = 4, NULL, '2026-12-30 10:00:00+00:00'),
                        '2026-12-30 10:00:00+00:00' FROM projects",
                // 1 has a few that ended, and 2 more than a sync reads. 3 and 4 have none, and nobody knows more than the last read.
                "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 39)
                 INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, head_branch, head_sha,
                                            base_branch, created_at, updated_at, closed_at, synced_at, row_hash)
                 SELECT p.id, p.id, i + 1, 'r', 't', 'u', 'closed', 'b', 's', 'main', '2026-10-01T00:00:00Z', '2026-10-02T00:00:00Z',
                        '2026-10-02T00:00:00Z', iif(i = 1, '2026-12-28 03:00:00+00:00', '2026-12-30 10:00:00+00:00'), 'h'
                 FROM projects p, n WHERE p.id IN (2, 5, 6) OR (p.id = 1 AND i < 4)",
            ] {
                sql(statement).unwrap().statement().await.unwrap();
            }
            migrate(|_| true).await.unwrap();
            let connected = connected(&[1, 2, 3, 4, 5, 6]).await.unwrap();
            let since = connected.iter().map(|one| match one.reading {
                Reading::Stored { since, .. } => Some(since.to_rfc3339()),
                _ => None,
            });
            let read = Some("2026-12-28T03:00:00+00:00".to_owned());
            let last = Some("2026-12-30T10:00:00+00:00".to_owned());
            assert_eq!(
                since.collect::<Vec<_>>(),
                [read.clone(), read.clone(), last.clone(), last, None, read]
            );
            assert_eq!(connected[4].repository, "acme/other5");
            // 6 was renamed. Pull requests that no sync read since still have the first name of all.
            let names = |one: &Connected| {
                let names = one.names.iter().map(|one| one.name.to_lowercase());
                names.collect::<std::collections::BTreeSet<_>>()
            };
            assert_eq!(names(&connected[5]), ["acme/other6", "acme/p6", "r"].map(String::from).into());
            assert_eq!(names(&connected[2]), ["acme/p3".to_owned()].into());
            assert_eq!(names(&connected[4]), [].into());
            let left = sql("SELECT count(*) FROM pull_requests WHERE project_id = 5");
            assert_eq!(left.unwrap().scalar::<i64>().await.unwrap(), Some(0));
        }));
    }
}
