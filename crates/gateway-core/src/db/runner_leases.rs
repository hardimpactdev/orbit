//! Atomic SQLite leases for dynamic self-hosted CI runner overflow (`ci:runner-lease`).
//!
//! Each workflow attempt (`repository_id`, `run_id`, `run_attempt`) requests runner assignments
//! for its selected jobs in one atomic transaction. Available warm self-hosted slots (up to
//! `capacity`) are leased in descending priority order; every remaining job immediately overflows
//! to the GitHub-hosted fallback runner (`ubuntu-24.04`).
//!
//! Leases auto-heal in three ways:
//! - hard TTL expiry (`expires_at <= now`),
//! - run-attempt completion observed in `ci_actions_attempts`,
//! - per-job completion observed in `ci_actions_jobs` once all leased slots for an attempt appear.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

use super::{Result, sql, ts};

/// How long released lease rows are retained before opportunistic pruning.
pub const RELEASED_RETENTION: TimeDelta = TimeDelta::days(7);

/// One job requested by a workflow's `plan` job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRequestJob {
    pub key: String,
    pub priority: u16,
}

/// Atomic lease outcome returned to `plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LeaseAllocation {
    pub pool: String,
    pub capacity: usize,
    pub leased: usize,
    pub active_after: usize,
    pub ttl_seconds: i64,
    pub replayed: bool,
    pub assignments: BTreeMap<String, String>,
}

/// Atomically reconciles existing leases, replays idempotently if `(run_id, run_attempt)` already
/// leased for `pool`, or grants up to `capacity` active slots in descending `(priority, key)` order.
#[allow(clippy::too_many_arguments)]
pub async fn allocate_leases(
    repository_id: i64,
    pool: &str,
    fallback_runner: &str,
    run_id: i64,
    run_attempt: i64,
    jobs: &[LeaseRequestJob],
    capacity: usize,
    ttl: TimeDelta,
    now: DateTime<Utc>,
) -> Result<LeaseAllocation> {
    let now_s = ts(now);
    let expires_s = ts(now + ttl);
    let prune_before_s = ts(now - RELEASED_RETENTION);
    let pool_s = pool.to_owned();
    let fallback_s = fallback_runner.to_owned();
    let jobs_owned = jobs.to_vec();

    super::transaction(async |_| {
        // 1. Reap expired leases.
        sql(
            "UPDATE ci_runner_leases
             SET released_at = ?1
             WHERE repository_id = ?2
               AND pool = ?3
               AND released_at IS NULL
               AND expires_at <= ?1",
        )?
        .bind(&now_s)
        .bind(repository_id)
        .bind(&pool_s)
        .update()
        .await?;

        // 2. Release active leases whose run attempt is already observed completed.
        sql(
            "UPDATE ci_runner_leases
             SET released_at = ?1
             WHERE repository_id = ?2
               AND pool = ?3
               AND released_at IS NULL
               AND EXISTS (
                   SELECT 1
                   FROM ci_actions_attempts a
                   WHERE a.repository_id = ci_runner_leases.repository_id
                     AND a.run_id = ci_runner_leases.run_id
                     AND a.run_attempt = ci_runner_leases.run_attempt
                     AND a.status = 'completed'
               )",
        )?
        .bind(&now_s)
        .bind(repository_id)
        .bind(&pool_s)
        .update()
        .await?;

        // 3. Reconcile per-job completions observed in `ci_actions_jobs` for still-active attempts.
        let active_rows = sql(
            "SELECT run_id, run_attempt, job_key
             FROM ci_runner_leases
             WHERE repository_id = ?1
               AND pool = ?2
               AND runner = ?2
               AND released_at IS NULL
             ORDER BY run_id ASC, run_attempt ASC, job_key ASC",
        )?
        .bind(repository_id)
        .bind(&pool_s)
        .select()
        .await?;

        let mut active_by_attempt: BTreeMap<(i64, i64), Vec<String>> = BTreeMap::new();
        for row in active_rows {
            let r_id: i64 = row.try_get(0)?;
            let r_att: i64 = row.try_get(1)?;
            let key: String = row.try_get(2)?;
            active_by_attempt.entry((r_id, r_att)).or_default().push(key);
        }

        for ((att_run_id, att_num), leased_keys) in &active_by_attempt {
            let obs_rows = sql(
                "SELECT labels, status
                 FROM ci_actions_jobs
                 WHERE repository_id = ?1
                   AND run_id = ?2
                   AND run_attempt = ?3",
            )?
            .bind(repository_id)
            .bind(*att_run_id)
            .bind(*att_num)
            .select()
            .await?;

            let mut obs_total = 0usize;
            let mut obs_active = 0usize;
            for row in obs_rows {
                let labels_raw: String = row.try_get(0)?;
                let status: String = row.try_get(1)?;
                if labels_contain(&labels_raw, &pool_s) {
                    obs_total += 1;
                    if status != "completed" {
                        obs_active += 1;
                    }
                }
            }

            // Only release early once the observer has seen at least as many pool jobs for this
            // attempt as we leased, so newly queued jobs that have not expanded yet are never
            // released prematurely.
            if obs_total >= leased_keys.len() && obs_active < leased_keys.len() {
                let to_release = leased_keys.len() - obs_active;
                for key in leased_keys.iter().take(to_release) {
                    sql(
                        "UPDATE ci_runner_leases
                         SET released_at = ?1
                         WHERE repository_id = ?2
                           AND pool = ?3
                           AND run_id = ?4
                           AND run_attempt = ?5
                           AND job_key = ?6
                           AND released_at IS NULL",
                    )?
                    .bind(&now_s)
                    .bind(repository_id)
                    .bind(&pool_s)
                    .bind(*att_run_id)
                    .bind(*att_num)
                    .bind(key)
                    .update()
                    .await?;
                }
            }
        }

        // 4. Prune old released rows opportunistically.
        sql(
            "DELETE FROM ci_runner_leases
             WHERE released_at IS NOT NULL
               AND released_at < ?1",
        )?
        .bind(&prune_before_s)
        .update()
        .await?;

        // 5. Idempotent replay if this (run_id, run_attempt) already recorded assignments.
        let existing = sql(
            "SELECT job_key, runner
             FROM ci_runner_leases
             WHERE repository_id = ?1
               AND pool = ?2
               AND run_id = ?3
               AND run_attempt = ?4
             ORDER BY job_key ASC",
        )?
        .bind(repository_id)
        .bind(&pool_s)
        .bind(run_id)
        .bind(run_attempt)
        .select()
        .await?;

        if !existing.is_empty() {
            let mut assignments = BTreeMap::new();
            let mut leased = 0usize;
            for row in existing {
                let key: String = row.try_get(0)?;
                let runner: String = row.try_get(1)?;
                if runner == pool_s {
                    leased += 1;
                }
                assignments.insert(key, runner);
            }
            let active_after = count_occupied(repository_id, &pool_s).await?;
            return Ok(LeaseAllocation {
                pool: pool_s,
                capacity,
                leased,
                active_after,
                ttl_seconds: ttl.num_seconds(),
                replayed: true,
                assignments,
            });
        }

        // 6. Count occupied slots: active leases + observed active pool jobs on unleased attempts.
        let occupied = count_occupied(repository_id, &pool_s).await?;
        let free = capacity.saturating_sub(occupied);

        // 7. Sort requested jobs by descending priority, tie-breaking deterministically by key.
        let mut ordered = jobs_owned;
        ordered.sort_by(|a, b| (Reverse(a.priority), &a.key).cmp(&(Reverse(b.priority), &b.key)));

        let mut assignments = BTreeMap::new();
        let mut leased = 0usize;
        for job in ordered {
            if assignments.contains_key(&job.key) {
                continue;
            }
            let grant_self_hosted = leased < free;
            let runner = if grant_self_hosted {
                leased += 1;
                &pool_s
            } else {
                &fallback_s
            };
            let released_at: Option<&str> = if grant_self_hosted {
                None
            } else {
                Some(&now_s)
            };
            sql(
                "INSERT INTO ci_runner_leases
                    (repository_id, pool, run_id, run_attempt, job_key, runner, leased_at, expires_at, released_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .bind(repository_id)
            .bind(&pool_s)
            .bind(run_id)
            .bind(run_attempt)
            .bind(&job.key)
            .bind(runner)
            .bind(&now_s)
            .bind(&expires_s)
            .bind(released_at)
            .update()
            .await?;
            assignments.insert(job.key, runner.clone());
        }

        Ok(LeaseAllocation {
            pool: pool_s,
            capacity,
            leased,
            active_after: occupied + leased,
            ttl_seconds: ttl.num_seconds(),
            replayed: false,
            assignments,
        })
    })
    .await
}

async fn count_occupied(repository_id: i64, pool: &str) -> Result<usize> {
    let leased_rows = sql("SELECT run_id, run_attempt
         FROM ci_runner_leases
         WHERE repository_id = ?1
           AND pool = ?2
           AND runner = ?2
           AND released_at IS NULL")?
    .bind(repository_id)
    .bind(pool)
    .select()
    .await?;

    let mut leased_attempts = BTreeSet::new();
    let active_leased = leased_rows.len();
    for row in leased_rows {
        let r_id: i64 = row.try_get(0)?;
        let r_att: i64 = row.try_get(1)?;
        leased_attempts.insert((r_id, r_att));
    }

    // Also count active pool jobs observed in `ci_actions_jobs` from unleased attempts (e.g. during
    // rollout or manual workflow_dispatch) so we never over-subscribe the pool.
    let obs_active_rows = sql("SELECT run_id, run_attempt, labels
         FROM ci_actions_jobs
         WHERE repository_id = ?1
           AND status != 'completed'")?
    .bind(repository_id)
    .select()
    .await?;

    let mut unleased_observed = 0usize;
    for row in obs_active_rows {
        let r_id: i64 = row.try_get(0)?;
        let r_att: i64 = row.try_get(1)?;
        let labels_raw: String = row.try_get(2)?;
        if !leased_attempts.contains(&(r_id, r_att)) && labels_contain(&labels_raw, pool) {
            unleased_observed += 1;
        }
    }

    Ok(active_leased + unleased_observed)
}

fn labels_contain(labels_json: &str, expected: &str) -> bool {
    serde_json::from_str::<Vec<String>>(labels_json)
        .is_ok_and(|labels| labels.iter().any(|l| l == expected))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::actions::{self, Attempt, Job, Observed, Progress, Status};

    fn job(key: &str, priority: u16) -> LeaseRequestJob {
        LeaseRequestJob {
            key: key.to_owned(),
            priority,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn leases_respect_capacity_priority_overflow_and_replay() {
        let now = Utc::now();
        let repo = 1_486_801_149;
        let ttl = TimeDelta::minutes(15);

        let first = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            1001,
            1,
            &[
                job("rust-clippy", 20),
                job("conn-server-musl", 100),
                job("rust", 90),
                job("conn-checks-api", 80),
                job("nats", 60),
            ],
            3,
            ttl,
            now,
        )
        .await
        .expect("first lease");

        assert_eq!(first.leased, 3);
        assert_eq!(first.active_after, 3);
        assert!(!first.replayed);
        assert_eq!(first.assignments["conn-server-musl"], "orbit-linux");
        assert_eq!(first.assignments["rust"], "orbit-linux");
        assert_eq!(first.assignments["conn-checks-api"], "orbit-linux");
        assert_eq!(first.assignments["nats"], "ubuntu-24.04");
        assert_eq!(first.assignments["rust-clippy"], "ubuntu-24.04");

        // Idempotent replay for the same (run_id, run_attempt) returns identical assignments.
        let replay = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            1001,
            1,
            &[job("nats", 60)],
            3,
            ttl,
            now + TimeDelta::seconds(5),
        )
        .await
        .expect("replay lease");
        assert!(replay.replayed);
        assert_eq!(replay.assignments, first.assignments);
        assert_eq!(replay.active_after, 3);

        // Concurrent second PR while pool is full immediately overflows every job to hosted.
        let second = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            1002,
            1,
            &[job("rust", 90), job("nats", 60)],
            3,
            ttl,
            now + TimeDelta::seconds(10),
        )
        .await
        .expect("second lease");
        assert_eq!(second.leased, 0);
        assert_eq!(second.active_after, 3);
        assert_eq!(second.assignments["rust"], "ubuntu-24.04");
        assert_eq!(second.assignments["nats"], "ubuntu-24.04");

        // After TTL expiry, third PR gets the freed slots.
        let third = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            1003,
            1,
            &[job("rust", 90), job("nats", 60)],
            3,
            ttl,
            now + TimeDelta::minutes(16),
        )
        .await
        .expect("third lease");
        assert_eq!(third.leased, 2);
        assert_eq!(third.active_after, 2);
        assert_eq!(third.assignments["rust"], "orbit-linux");
        assert_eq!(third.assignments["nats"], "orbit-linux");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn reconciles_early_release_from_observed_job_completions_and_counts_unleased() {
        let now = Utc::now();
        let repo = 1_486_801_149;
        let ttl = TimeDelta::minutes(15);

        // Seed observed source row so ci_actions_attempts/jobs FK passes.
        actions::add_source(repo, 164_772_419, now)
            .await
            .expect("source");

        // Run 2001 leases all 3 slots.
        let first = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            2001,
            1,
            &[job("a", 100), job("b", 90), job("c", 80)],
            3,
            ttl,
            now,
        )
        .await
        .expect("run 2001");
        assert_eq!(first.leased, 3);

        // Observer sees all 3 orbit-linux jobs for run 2001, with 2 already completed.
        let attempt = Attempt {
            repository_id: repo,
            run_id: 2001,
            run_attempt: 1,
            workflow: "CI".to_owned(),
            head_sha: "a".repeat(40),
            event: "pull_request".to_owned(),
            pull_request: Some(42),
            status: Status::InProgress,
            completed_at: None,
            read_at: now + TimeDelta::seconds(30),
        };
        let obs_jobs = vec![
            Job {
                job_id: 1,
                labels: vec!["orbit-linux".to_owned()],
                status: Status::Completed,
                created_at: now,
                started_at: Some(now),
                completed_at: Some(now + TimeDelta::seconds(20)),
                runner_id: Some(30),
                runner_name: Some("orbit-linux-beast-1".to_owned()),
                conclusion: Some("success".to_owned()),
                read_at: now + TimeDelta::seconds(30),
            },
            Job {
                job_id: 2,
                labels: vec!["orbit-linux".to_owned()],
                status: Status::Completed,
                created_at: now,
                started_at: Some(now),
                completed_at: Some(now + TimeDelta::seconds(25)),
                runner_id: Some(31),
                runner_name: Some("orbit-linux-beast-2".to_owned()),
                conclusion: Some("success".to_owned()),
                read_at: now + TimeDelta::seconds(30),
            },
            Job {
                job_id: 3,
                labels: vec!["orbit-linux".to_owned()],
                status: Status::InProgress,
                created_at: now,
                started_at: Some(now),
                completed_at: None,
                runner_id: Some(24),
                runner_name: Some("sabre".to_owned()),
                conclusion: None,
                read_at: now + TimeDelta::seconds(30),
            },
        ];
        actions::record(
            repo,
            &[Observed {
                attempt,
                jobs: obs_jobs,
            }],
            &Progress::default(),
            now + TimeDelta::seconds(30),
        )
        .await
        .expect("record attempt");

        // Also seed 1 unleased active orbit-linux job from run 1999.
        let unleased_attempt = Attempt {
            repository_id: repo,
            run_id: 1999,
            run_attempt: 1,
            workflow: "CI".to_owned(),
            head_sha: "b".repeat(40),
            event: "push".to_owned(),
            pull_request: None,
            status: Status::InProgress,
            completed_at: None,
            read_at: now + TimeDelta::seconds(30),
        };
        let unleased_jobs = vec![Job {
            job_id: 99,
            labels: vec!["orbit-linux".to_owned()],
            status: Status::InProgress,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            runner_id: Some(30),
            runner_name: Some("orbit-linux-beast-1".to_owned()),
            conclusion: None,
            read_at: now + TimeDelta::seconds(30),
        }];
        actions::record(
            repo,
            &[Observed {
                attempt: unleased_attempt,
                jobs: unleased_jobs,
            }],
            &Progress::default(),
            now + TimeDelta::seconds(30),
        )
        .await
        .expect("record unleased");

        // Now 2001 has 1 active slot + 1999 has 1 unleased active slot = 2 occupied -> 1 free!
        let next = allocate_leases(
            repo,
            "orbit-linux",
            "ubuntu-24.04",
            2002,
            1,
            &[job("rust", 90), job("nats", 60)],
            3,
            ttl,
            now + TimeDelta::seconds(40),
        )
        .await
        .expect("run 2002");
        assert_eq!(next.leased, 1);
        assert_eq!(next.active_after, 3);
        assert_eq!(next.assignments["rust"], "orbit-linux");
        assert_eq!(next.assignments["nats"], "ubuntu-24.04");
    }
}
