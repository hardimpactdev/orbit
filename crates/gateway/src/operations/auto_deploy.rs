//! Automatic deployment of production Instances, run by the Gateway every minute at second 30 (Orbit's production
//! policy, `docs/cli/instance/auto-deploy.mmd`, without Swamp: no schedule to publish and no callback).
//!
//! For each active production Instance with automatic deployment on, the tick reads its deployment branch's head. With
//! a `merge_check`, it walks the branch's first-parent history back to the live commit and takes the newest commit that
//! descends from live, is not blocked and whose check passed; without one, the head. It then starts the same
//! `instance.deploy` a caller starts, pinned to that commit, with the automatic origin.
//!
//! Everything the policy remembers comes from the deployment history, as Orbit's `AutomaticDeployHistory` derives it:
//!
//! - A manual deploy or any rollback after the row automatic deployment resumed after pauses it until it is enabled
//!   again.
//! - Every rollback blocks the commit it moved away from.
//! - An automatic deploy that failed before its deploy steps ran is retried after 10, then 20 minutes, and its third
//!   failure blocks the commit; `deployment.node_capacity` waits 10 minutes and never counts. Any later failure blocks
//!   the commit at once.
//!
//! The tick's result (`up_to_date`, `started`, `deploying`, `gate_pending`, `gate_failed`, `no_green_commit`,
//! `commit_failed`, `busy`, `backing_off`, `paused`, `not_deployed`, `failed`) is stored on the Instance.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use super::{db_err, instances as ops};
use crate::{
    AppState,
    db::{
        self,
        deployments::{self as ddb, Deployment, kind, origin},
        instances::{self as idb, Instance},
        projects::{self as pdb, Project},
    },
    source::{self, Gate, SourceError},
};

/// The second of each minute the tick runs at (Orbit's `30 * * * * *`).
pub const TICK_SECOND: u32 = 30;
const RETRY_MINUTES: [i64; 2] = [10, 20];
const CAPACITY_RETRY_MINUTES: i64 = 10;
/// Failures before the deploy steps ran that block a commit.
const ATTEMPTS: usize = 3;

/// Why automatic deployment is paused: the manual run after it last resumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pause {
    pub reason: &'static str,
    pub deployment_id: i64,
    pub commit: Option<String>,
    pub paused_at: DateTime<Utc>,
}

impl Pause {
    pub fn to_json(&self) -> Value {
        json!({"reason": self.reason, "deployment_id": self.deployment_id, "commit": self.commit,
            "paused_at": self.paused_at})
    }
}

/// What the history says about the policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    pub pause: Option<Pause>,
    /// Commits that never deploy automatically again.
    pub blocked: BTreeSet<String>,
    /// Commits whose next automatic attempt waits until then.
    pub retry_at: Vec<(String, DateTime<Utc>)>,
}

impl History {
    fn retry_due(&self, commit: &str, now: DateTime<Utc>) -> bool {
        self.retry_at
            .iter()
            .all(|(c, at)| c != commit || *at <= now)
    }
}

/// A failure before any deploy step ran: the cause was the node or the network, not the commit.
fn transient(d: &Deployment) -> bool {
    match d.failed_step.as_deref() {
        None => !matches!(
            d.error_code.as_deref(),
            Some(
                "deployment.cancelled"
                    | "deployment.commit_not_on_branch"
                    | "deployment.selection_invalid"
                    | "deployment.step_failed"
                    | "deployment.not_ready"
                    | "deployment.switch_failed"
            )
        ),
        Some("recover" | "capacity" | "source") => true,
        Some("build") => d.error_code.as_deref() != Some("deployment.step_failed"),
        Some(_) => false,
    }
}

/// Reads the policy's memory from the Instance's rows (oldest first), after `resumed_after`.
pub fn history(rows: &[Deployment], resumed_after: i64) -> History {
    let mut h = History::default();
    let mut attempts: Vec<(String, usize)> = Vec::new();
    for d in rows {
        if d.kind == kind::ROLLBACK
            && let Some(from) = &d.from_commit
            && d.commit.as_ref() != Some(from)
        {
            h.blocked.insert(from.clone());
        }
        if d.id <= resumed_after {
            continue;
        }
        if d.kind == kind::ROLLBACK || d.origin == origin::MANUAL {
            h.pause = Some(Pause {
                reason: if d.kind == kind::ROLLBACK {
                    "rollback"
                } else {
                    "manual_deploy"
                },
                deployment_id: d.id,
                commit: d.commit.clone(),
                paused_at: d.started_at,
            });
            continue;
        }
        let (Some(commit), Some(finished)) = (&d.commit, d.finished_at) else {
            continue;
        };
        if d.status != ddb::status::FAILED || d.error_code.as_deref() == Some("deployment.paused") {
            continue;
        }
        if d.error_code.as_deref() == Some("deployment.node_capacity") {
            h.retry_at.retain(|(c, _)| c != commit);
            h.retry_at.push((
                commit.clone(),
                finished + Duration::minutes(CAPACITY_RETRY_MINUTES),
            ));
            continue;
        }
        if !transient(d) {
            h.blocked.insert(commit.clone());
            continue;
        }
        let n = match attempts.iter_mut().find(|(c, _)| c == commit) {
            Some((_, n)) => {
                *n += 1;
                *n
            }
            None => {
                attempts.push((commit.clone(), 1));
                1
            }
        };
        h.retry_at.retain(|(c, _)| c != commit);
        if n >= ATTEMPTS {
            h.blocked.insert(commit.clone());
        } else {
            h.retry_at.push((
                commit.clone(),
                finished + Duration::minutes(RETRY_MINUTES[n - 1]),
            ));
        }
    }
    h
}

/// The source facts one tick read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub head: String,
    /// With a `merge_check`: the first-parent commits from the head back to live, newest first, with whether each
    /// descends from live and its gate.
    pub candidates: Option<Vec<(String, bool, Gate)>>,
}

/// What a tick decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Deploy(String),
    /// A result with the commit it is about.
    Rest(&'static str, Option<String>),
}

/// Orbit's production policy for one Instance whose live commit is `live`.
pub fn decide(live: &str, facts: &Facts, h: &History, now: DateTime<Utc>) -> Decision {
    let head = facts.head.clone();
    if head == live {
        return Decision::Rest("up_to_date", Some(head));
    }
    let Some(candidates) = &facts.candidates else {
        if h.blocked.contains(&head) {
            return Decision::Rest("commit_failed", Some(head));
        }
        if !h.retry_due(&head, now) {
            return Decision::Rest("backing_off", Some(head));
        }
        return Decision::Deploy(head);
    };
    let mut head_gate = None;
    for (sha, descends, gate) in candidates {
        if *sha == head {
            head_gate = Some(*gate);
        }
        if !descends || h.blocked.contains(sha) || *gate != Gate::Passed {
            continue;
        }
        if !h.retry_due(sha, now) {
            return Decision::Rest("backing_off", Some(sha.clone()));
        }
        return Decision::Deploy(sha.clone());
    }
    let head_eligible = candidates
        .iter()
        .any(|(sha, descends, _)| *sha == head && *descends && !h.blocked.contains(sha));
    match head_gate {
        _ if !head_eligible => Decision::Rest("no_green_commit", Some(head)),
        Some(Gate::Pending) => Decision::Rest("gate_pending", Some(head)),
        Some(Gate::Failed) => Decision::Rest("gate_failed", Some(head)),
        _ => Decision::Rest("no_green_commit", Some(head)),
    }
}

/// The Instance's history rows, oldest first.
async fn rows(instance_id: i64) -> Result<Vec<Deployment>, String> {
    let mut rows = ddb::for_instance(instance_id).await.map_err(db_err)?;
    rows.sort_by_key(|d| d.id);
    Ok(rows)
}

/// The policy memory of an Instance, for `instance:show` and admission.
pub async fn memory(i: &Instance) -> Result<History, String> {
    Ok(history(&rows(i.id).await?, i.auto_deploy.resumed_after))
}

/// Reads the source facts: the head, and with a gate the candidates and their checks.
async fn facts(
    api: &str,
    p: &Project,
    branch: &str,
    live: &str,
    gate: Option<&str>,
) -> Result<Facts, SourceError> {
    let head = source::head(api, p, branch).await?;
    let Some(gate) = gate else {
        return Ok(Facts {
            head,
            candidates: None,
        });
    };
    if head == live {
        return Ok(Facts {
            head,
            candidates: Some(Vec::new()),
        });
    }
    let walked = source::commits(api, p, branch, live).await?;
    let mut candidates = Vec::with_capacity(walked.commits.len());
    let mut checks_token: Option<String> = None;
    for c in walked.commits {
        let state = if c.descends {
            let token = match &checks_token {
                Some(t) => t,
                None => checks_token.insert(source::checks_token(api, p).await?),
            };
            Gate::from(
                source::checks_with_token(api, p, token, &c.sha, gate)
                    .await?
                    .state,
            )
        } else {
            Gate::Failed
        };
        candidates.push((c.sha, c.descends, state));
    }
    Ok(Facts {
        head: walked.head,
        candidates: Some(candidates),
    })
}

/// One tick for every Instance with automatic deployment on. A failure of one never stops the others.
pub async fn tick(state: &AppState) {
    let instances = match idb::auto_deploying().await {
        Ok(i) => i,
        Err(err) => {
            tracing::error!(%err, "auto-deploy: list Instances");
            return;
        }
    };
    for i in instances {
        if let Err(err) = tick_one(state, &i).await {
            tracing::warn!(instance = i.id, %err, "auto-deploy tick");
        }
    }
}

fn result(r: &str, commit: Option<&str>, head: Option<&str>) -> Value {
    json!({"result": r, "commit": commit, "head": head, "error_code": null, "message": null})
}

async fn store(i: &Instance, mut next: Value) -> Result<(), String> {
    let prev = i.auto_deploy.state.clone().unwrap_or(Value::Null);
    let same = prev["result"] == next["result"] && prev["commit"] == next["commit"];
    next["since"] = if same && !prev["since"].is_null() {
        prev["since"].clone()
    } else {
        json!(Utc::now())
    };
    if prev == next {
        return Ok(());
    }
    if !same {
        tracing::info!(instance = i.id, result = %next["result"], commit = %next["commit"], "auto-deploy result");
    }
    idb::set_auto_deploy_state(i.id, &next)
        .await
        .map_err(db_err)
}

async fn tick_one(state: &AppState, i: &Instance) -> Result<(), String> {
    let p = pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .ok_or("the Instance's Project is gone")?;
    let h = memory(i).await?;
    if let Some(pause) = &h.pause {
        let mut v = result("paused", pause.commit.as_deref(), None);
        v["pause"] = pause.to_json();
        return store(i, v).await;
    }
    let Some(live) = i.release_live.clone() else {
        return store(i, result("not_deployed", None, None)).await;
    };
    if let Some(running) = running_deploy(i.id).await? {
        let r = if running == origin::AUTOMATIC {
            "deploying"
        } else {
            "busy"
        };
        return store(i, result(r, None, None)).await;
    }
    let branch = i
        .deployment_branch()
        .ok_or("the Instance has no deployment branch")?;
    let facts = match facts(
        &state.github_api,
        &p,
        branch,
        &live,
        i.auto_deploy.merge_check.as_deref(),
    )
    .await
    {
        Ok(f) => f,
        Err(e) => {
            let mut v = result("failed", None, None);
            v["error_code"] = json!(e.code());
            v["message"] = json!(e.to_string());
            return store(i, v).await;
        }
    };
    match decide(&live, &facts, &h, Utc::now()) {
        Decision::Rest(r, commit) => {
            store(i, result(r, commit.as_deref(), Some(&facts.head))).await
        }
        Decision::Deploy(commit) => {
            let v = match admit(state, i.id, &commit).await {
                Ok(op) => {
                    let mut v = result("started", Some(&commit), Some(&facts.head));
                    v["operation"] = json!(op.id);
                    v
                }
                Err((code, message)) => {
                    let mut v = result("failed", Some(&commit), Some(&facts.head));
                    v["error_code"] = json!(code);
                    v["message"] = json!(message);
                    v
                }
            };
            store(i, v).await
        }
    }
}

/// The origin of a deploy or rollback that holds the Instance now.
async fn running_deploy(instance_id: i64) -> Result<Option<String>, String> {
    let busy = idb::busy(instance_id, &ops::holding_kinds())
        .await
        .map_err(db_err)?;
    if !busy {
        return Ok(None);
    }
    let running = ddb::for_instance(instance_id)
        .await
        .map_err(db_err)?
        .into_iter()
        .find(|d| d.status == ddb::status::RUNNING);
    Ok(Some(
        running.map_or_else(|| origin::MANUAL.to_owned(), |d| d.origin),
    ))
}

/// Admits an automatic deploy of `commit` under the Instance's row: still on, unpaused, not blocked and free, as Orbit's
/// admission rechecks after the tick's read.
pub async fn admit(
    state: &AppState,
    id: i64,
    commit: &str,
) -> Result<db::Operation, (&'static str, String)> {
    let internal = |e: laravel::Error| ("internal", e.to_string());
    let checked = laravel::db::transaction(async |_| {
        let Some(i) = idb::get(id).await? else {
            return Ok(Err((
                "deployment.paused",
                "the Instance is gone".to_owned(),
            )));
        };
        if !i.auto_deploy.enabled || i.status != idb::status::ACTIVE {
            return Ok(Err((
                "deployment.paused",
                "automatic deployment is off".to_owned(),
            )));
        }
        let rows = {
            let mut r = ddb::for_instance(id).await?;
            r.sort_by_key(|d| d.id);
            r
        };
        let h = history(&rows, i.auto_deploy.resumed_after);
        if h.pause.is_some() {
            return Ok(Err((
                "deployment.paused",
                "a manual deploy or rollback paused automatic deployment".to_owned(),
            )));
        }
        if h.blocked.contains(commit) {
            return Ok(Err((
                "deployment.commit_blocked",
                format!("{commit} is blocked"),
            )));
        }
        if idb::busy(id, &ops::holding_kinds()).await? {
            return Ok(Err((
                "operation.target_busy",
                format!("instance {id} is busy"),
            )));
        }
        let op = super::record(
            &i.node,
            ops::DEPLOY,
            json!({"instance_id": id, "commit": commit, "origin": origin::AUTOMATIC}),
        )
        .await?;
        Ok(Ok((op, i.node)))
    })
    .await
    .map_err(internal)??;
    let (op, _) = checked;
    let commit = commit.to_owned();
    super::run(state, op.clone(), move |s| {
        ops::deploy(s, id, Some(commit), origin::AUTOMATIC.to_owned())
    });
    Ok(op)
}

/// Runs [`tick`] every minute at second [`TICK_SECOND`], for as long as the Gateway runs.
pub async fn run(state: AppState) {
    loop {
        let now = Utc::now();
        let second = i64::from(chrono::Timelike::second(&now));
        let wait = (i64::from(TICK_SECOND) - second).rem_euclid(60);
        let wait = if wait == 0 { 60 } else { wait };
        tokio::time::sleep(std::time::Duration::from_secs(wait.unsigned_abs())).await;
        tick(&state).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(n: u8) -> String {
        format!("{n:0>40}")
    }

    fn row(id: i64, kind_: &str, origin_: &str, commit: u8, from: u8, status: &str) -> Deployment {
        let t = Utc::now() - Duration::minutes(60 - id);
        Deployment {
            id,
            instance_id: 1,
            operation: format!("op-{id}"),
            kind: kind_.into(),
            origin: origin_.into(),
            branch: Some("main".into()),
            commit: Some(sha(commit)),
            from_commit: Some(sha(from)),
            status: status.into(),
            failed_step: None,
            error_code: None,
            selected_release: None,
            events: json!([]),
            best_effort_steps: None,
            started_at: t,
            finished_at: Some(t),
        }
    }

    fn failed(id: i64, commit: u8, step: Option<&str>, code: &str) -> Deployment {
        let mut d = row(
            id,
            kind::DEPLOY,
            origin::AUTOMATIC,
            commit,
            1,
            ddb::status::FAILED,
        );
        d.failed_step = step.map(str::to_owned);
        d.error_code = Some(code.into());
        d
    }

    #[test]
    fn a_manual_run_after_the_resume_pauses_and_a_rollback_blocks_the_rolled_away_commit() {
        let rows = vec![
            row(1, kind::DEPLOY, origin::MANUAL, 2, 1, "succeeded"),
            row(2, kind::ROLLBACK, origin::MANUAL, 1, 2, "succeeded"),
        ];
        let h = history(&rows, 0);
        assert_eq!(h.pause.as_ref().unwrap().reason, "rollback");
        assert!(h.blocked.contains(&sha(2)));
        // Enabling again resumes after the rollback; its block stays.
        let h = history(&rows, 2);
        assert!(h.pause.is_none());
        assert!(h.blocked.contains(&sha(2)));
        assert!(history(&rows[..1], 0).pause.is_some());
        assert!(history(&rows[..1], 1).pause.is_none());
    }

    #[test]
    fn early_failures_back_off_ten_then_twenty_minutes_and_the_third_blocks() {
        let one = vec![failed(1, 5, Some("build"), "git.fetch_failed")];
        let h = history(&one, 0);
        assert!(!h.blocked.contains(&sha(5)));
        let at = h.retry_at[0].1;
        assert_eq!(at, one[0].finished_at.unwrap() + Duration::minutes(10));
        assert!(!h.retry_due(&sha(5), at - Duration::seconds(1)) && h.retry_due(&sha(5), at));
        let two = vec![one[0].clone(), failed(2, 5, None, "deployment.failed")];
        let h = history(&two, 0);
        assert_eq!(
            h.retry_at[0].1,
            two[1].finished_at.unwrap() + Duration::minutes(20)
        );
        let three = vec![
            two[0].clone(),
            two[1].clone(),
            failed(3, 5, Some("capacity"), "deployment.failed"),
        ];
        assert!(history(&three, 0).blocked.contains(&sha(5)));
    }

    #[test]
    fn a_failure_in_a_step_or_later_blocks_at_once_and_capacity_never_counts() {
        for (step, code) in [
            (Some("build"), "deployment.step_failed"),
            (Some("ready"), "deployment.not_ready"),
            (Some("public"), "deployment.switch_failed"),
            (None, "deployment.cancelled"),
        ] {
            let h = history(&[failed(1, 5, step, code)], 0);
            assert!(h.blocked.contains(&sha(5)), "{step:?} {code}");
        }
        let cap: Vec<_> = (1..=4)
            .map(|id| failed(id, 5, None, "deployment.node_capacity"))
            .collect();
        let h = history(&cap, 0);
        assert!(!h.blocked.contains(&sha(5)));
        assert_eq!(h.retry_at.len(), 1);
        // Failures before the resume do not count.
        assert!(
            !history(&[failed(1, 5, Some("ready"), "deployment.not_ready")], 1)
                .blocked
                .contains(&sha(5))
        );
    }

    #[test]
    fn without_a_gate_every_new_head_deploys_unless_blocked_or_backing_off() {
        let now = Utc::now();
        let facts = Facts {
            head: sha(3),
            candidates: None,
        };
        let h = History::default();
        assert_eq!(
            decide(&sha(3), &facts, &h, now),
            Decision::Rest("up_to_date", Some(sha(3)))
        );
        assert_eq!(decide(&sha(1), &facts, &h, now), Decision::Deploy(sha(3)));
        let mut blocked = History::default();
        blocked.blocked.insert(sha(3));
        assert_eq!(
            decide(&sha(1), &facts, &blocked, now),
            Decision::Rest("commit_failed", Some(sha(3)))
        );
        let waiting = History {
            retry_at: vec![(sha(3), now + Duration::minutes(5))],
            ..History::default()
        };
        assert_eq!(
            decide(&sha(1), &facts, &waiting, now),
            Decision::Rest("backing_off", Some(sha(3)))
        );
    }

    #[test]
    fn with_a_gate_the_newest_green_descendant_deploys() {
        let now = Utc::now();
        let h = History::default();
        let facts = |c: Vec<(String, bool, Gate)>| Facts {
            head: sha(4),
            candidates: Some(c),
        };
        let f = facts(vec![
            (sha(4), true, Gate::Pending),
            (sha(3), true, Gate::Passed),
            (sha(2), true, Gate::Passed),
        ]);
        assert_eq!(decide(&sha(1), &f, &h, now), Decision::Deploy(sha(3)));
        let f = facts(vec![
            (sha(4), true, Gate::Pending),
            (sha(3), true, Gate::Failed),
        ]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("gate_pending", Some(sha(4)))
        );
        let f = facts(vec![(sha(4), true, Gate::Failed)]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("gate_failed", Some(sha(4)))
        );
        // A force push: nothing descends from live.
        let f = facts(vec![(sha(4), false, Gate::Failed)]);
        assert_eq!(
            decide(&sha(1), &f, &h, now),
            Decision::Rest("no_green_commit", Some(sha(4)))
        );
        // The green head is blocked; the older green one deploys.
        let mut blocked = History::default();
        blocked.blocked.insert(sha(4));
        let f = facts(vec![
            (sha(4), true, Gate::Passed),
            (sha(3), true, Gate::Passed),
        ]);
        assert_eq!(decide(&sha(1), &f, &blocked, now), Decision::Deploy(sha(3)));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_twenty_candidate_facts_walk_mints_one_installation_and_reuses_tokens() {
        use laravel::http::client;

        let identity = crate::db::github::Identity {
            app_id: 77,
            slug: "orbit-acme".into(),
            name: "Orbit Acme".into(),
            owner: "acme".into(),
            owner_type: crate::db::github::OwnerType::Organization,
            url: "https://github.com/apps/orbit-acme".into(),
        };
        assert!(
            crate::db::github::insert_app(
                &identity,
                crate::github::tests::TEST_KEY,
                None,
                Utc::now(),
            )
            .await
            .unwrap()
        );

        let project = Project {
            id: 1,
            name: "shop".into(),
            slug: "shop".into(),
            code: "SHO".into(),
            kind: "laravel-app".into(),
            repository_url: Some("https://github.com/a/shop".into()),
            repository_identity: Some("github.com/a/shop".into()),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let rows: Vec<Value> = (1..=21u8)
            .rev()
            .map(|n| {
                let parents = if n == 1 {
                    json!([])
                } else {
                    json!([{"sha": sha(n - 1)}])
                };
                json!({"sha": sha(n), "parents": parents})
            })
            .collect();
        let minted = |tok: &str, perm: &str| {
            json!({
                "token": tok,
                "expires_at": (Utc::now() + chrono::TimeDelta::minutes(59)).to_rfc3339(),
                "permissions": {perm: "read", "metadata": "read"},
            })
        };
        let api = "https://api.github.test";
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                client::sequence()
                    .push(json!({"id": 8}))
                    .push(client::response().status(500)),
            )
            .with(
                "api.github.test/app/installations/8/access_tokens",
                client::sequence()
                    .push(minted("ghs_contents", "contents"))
                    .push(minted("ghs_checks", "checks"))
                    .push(client::response().status(500)),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(21)}}),
            )
            .with("api.github.test/repos/a/shop/commits?*", json!(rows))
            .with(
                "api.github.test/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            )
            .with(
                "api.github.test/repos/a/shop/commits/*/check-runs?*",
                json!({"total_count": 0, "check_runs": []}),
            )
            .prevent_stray_requests();

        let first = facts(api, &project, "main", &sha(1), Some("CI"))
            .await
            .unwrap();
        assert_eq!(first.head, sha(21));
        assert_eq!(first.candidates.as_ref().unwrap().len(), source::CANDIDATES);
        // 1 installation + 1 contents token + 1 head + 1 commits + 20 compares + 1 checks token + 20 check-runs.
        http.assert_sent_count(45);
        http.assert_sent(|r| {
            r.url().contains("/check-runs?")
                && r.header("authorization") == Some("Bearer ghs_checks")
        });

        // A second tick within the cache lifetime mints zero installation lookups and zero tokens.
        let second = facts(api, &project, "main", &sha(1), Some("CI"))
            .await
            .unwrap();
        assert_eq!(
            second.candidates.as_ref().unwrap().len(),
            source::CANDIDATES
        );
        // + 1 head + 1 commits + 20 compares + 20 check-runs (0 installation, 0 access_tokens).
        http.assert_sent_count(87);
    }
}
