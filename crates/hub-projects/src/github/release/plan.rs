//! What each push to main needs deployed, from the release plan CI records on the commit itself.
//!
//! The job behind [`LINUX_CHECK`] writes the push's plan as an annotation on its own check run: the commit main was at
//! before (`base`) and the binaries that changed since (`releases`), without those the push only builds because an earlier
//! one left them unpublished: that earlier push names them itself. It also names the shipped runtimes the push changed that
//! no Hub release or fleet rollout deploys (`other_runtimes`), such as the Conn Server. GitHub keeps it with the commit. builds-main is no such record: it keeps 20 builds per binary, so a build that is missing there says nothing
//! about whether a commit needed one, and nothing here looks at it.
//!
//! What cannot be read, such as a commit from before the plan was recorded, is unknown, and unknown is never deployed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use laravel::http::client::reqwest::Method;
use serde::Deserialize;
use tokio::time::Instant;

use super::super::checks::{CHECK_APP, check_runs, valid_sha};
use super::super::repository::{CANDIDATES, Commit};
use super::super::{PAGE_SIZE, ok_json, request, send};
use super::{BRANCH, GitHubError, LINUX_CHECK, Result, Settings, Source};

/// The annotation's title in `.github/workflows/ci.yml`.
const TITLE: &str = "Linux release plan";
/// The most commits a merge queue lands in one push (`MAX_BATCH_STEPS` in `tools/ci-plan/github.py`). Only the last one
/// has a plan, which covers the others.
const MAX_PUSH: usize = 8;

/// The binaries a push needs deployed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub hub: bool,
    pub agent: bool,
    pub dns: bool,
    /// A runtime the Hub does not deploy, or one CI could not name. The Hub has no evidence that it ever shipped, so a
    /// merge that needs one is never deployed as far as the Hub can tell.
    pub other: bool,
}

/// One push's plan: it covers every commit after `base` up to the commit that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    base: String,
    needs: Needs,
}

/// What was read so far.
pub(super) type Cache = Arc<Mutex<Memory>>;

/// How many plans stay in memory. Merges that need another runtime stay undeployed and are asked about again and again,
/// so this spans far more than one deployment.
const CACHED: usize = 10_000;
/// How long a commit without a plan is not looked up again, once enough later pushes finished to have named it.
const UNKNOWN_FOR: Duration = Duration::from_secs(60 * 60);
/// How many commits [`Settings::needs`] looks up at GitHub in each [`LOOKUP_WINDOW`]. A Hub that just started knows none
/// of the undeployed merges; it learns them over several reports instead of spending the App's rate limit on one.
const LOOKUPS: usize = 60;
const LOOKUP_WINDOW: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
pub(super) struct Memory {
    /// A recorded plan never changes. A missing one may still come and is not kept here.
    plans: HashMap<String, Plan>,
    /// The commits no plan covers, and when that was found.
    unknown: HashMap<String, Instant>,
    /// When the current window began, and its lookups.
    lookups: Option<(Instant, usize)>,
}

impl Memory {
    /// Whether another commit may be looked up now, counting it when so.
    fn may_look_up(&mut self) -> bool {
        let now = Instant::now();
        let (began, count) = self
            .lookups
            .filter(|(began, _)| now.duration_since(*began) < LOOKUP_WINDOW)
            .unwrap_or((now, 0));
        self.lookups = Some((began, count + 1));
        count < LOOKUPS
    }

    fn is_unknown(&mut self, sha: &str) -> bool {
        self.unknown
            .retain(|_, found| found.elapsed() < UNKNOWN_FOR);
        self.unknown.contains_key(sha)
    }
}

/// Every field is required: a plan without one was not written by the CI this Hub knows.
#[derive(Deserialize)]
struct Recorded {
    base: String,
    releases: Vec<String>,
    other_runtimes: Vec<String>,
}

impl Plan {
    /// `None` for anything but exactly what CI writes, a binary this Hub does not know included.
    fn parse(message: &str) -> Option<Self> {
        let recorded: Recorded = serde_json::from_str(message).ok()?;
        let mut needs = Needs {
            other: !recorded.other_runtimes.is_empty(),
            ..Needs::default()
        };
        for release in &recorded.releases {
            match release.as_str() {
                "orbit-hub" => needs.hub = true,
                "orbit-agent" => needs.agent = true,
                "orbit-dns" => needs.dns = true,
                _ => return None,
            }
        }
        valid_sha(&recorded.base).then_some(Self {
            base: recorded.base,
            needs,
        })
    }
}

impl Settings {
    /// The newest main commit whose Hub is deployed while the Hub serves `hub`: `hub` itself, or a later one that
    /// passed [`LINUX_CHECK`] and [`Self::check`] when no push since `hub` needs another Hub or `orbit-dns`. An Agent
    /// or another runtime that a push needs does not end the walk: [`Self::needs`] answers for each merge.
    pub async fn deployed_through(&self, api: &str, hub: &str) -> Result<String> {
        let source = Source::open(self, api).await?;
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        let since = first_parents(rows, hub).unwrap_or_default();
        let mut deployed = Vec::new();
        let mut at = hub.to_owned();
        let mut unplanned = 0;
        for sha in since.into_iter().rev() {
            let Some(plan) = source.plan(&sha).await? else {
                unplanned += 1;
                if unplanned == MAX_PUSH {
                    break;
                }
                continue;
            };
            // A push that does not start where the last one ended leaves commits nobody planned.
            if plan.base != at || plan.needs.hub || plan.needs.dns {
                break;
            }
            unplanned = 0;
            at.clone_from(&sha);
            deployed.push(sha);
        }
        for sha in deployed.into_iter().rev().take(CANDIDATES) {
            if source.check_passed(&sha, LINUX_CHECK).await?
                && (self.check == LINUX_CHECK || source.check_passed(&sha, &self.check).await?)
            {
                return Ok(sha);
            }
        }
        Ok(hub.to_owned())
    }

    /// What the push that brought `commit` to main needs deployed. `None` when its plan cannot be read, or not yet.
    pub async fn needs(&self, api: &str, commit: &str) -> Result<Option<Needs>> {
        {
            let mut memory = self.memory();
            if let Some(plan) = memory.plans.get(commit) {
                return Ok(Some(plan.needs));
            }
            if memory.is_unknown(commit) || !memory.may_look_up() {
                return Ok(None);
            }
        }
        let source = Source::open(self, api).await?;
        if let Some(plan) = source.plan(commit).await? {
            return Ok(Some(plan.needs));
        }
        // It may have landed in one push with later commits, whose plan then starts at or before its parent.
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        let Some(mut since) = first_parents(rows, commit) else {
            self.remember_unknown(commit);
            return Ok(None);
        };
        since.reverse();
        let settled = since.len() >= MAX_PUSH;
        for (index, sha) in since.iter().take(MAX_PUSH - 1).enumerate() {
            if let Some(plan) = source.plan(sha).await? {
                let after = plan.base == commit || since[..index].contains(&plan.base);
                if !after {
                    return Ok(Some(plan.needs));
                }
                break;
            }
        }
        // Close to main's head its own run may only be late.
        if settled {
            self.remember_unknown(commit);
        }
        Ok(None)
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.plans.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember_unknown(&self, sha: &str) {
        self.memory().unknown.insert(sha.to_owned(), Instant::now());
    }
}

/// main's first parents after `commit`, newest first. `None` when `commit` is not among `rows`' first parents.
fn first_parents(rows: Vec<Commit>, commit: &str) -> Option<Vec<String>> {
    let mut at = rows.first()?.sha.clone();
    let mut parents: HashMap<_, _> = rows
        .into_iter()
        .map(|row| (row.sha, row.parents.into_iter().next()))
        .collect();
    let mut since = Vec::new();
    while at != commit {
        let parent = parents.remove(&at)??;
        since.push(at);
        at = parent.sha;
    }
    Some(since)
}

impl Source<'_> {
    /// The plan recorded on `sha`. `None` unless exactly one finished GitHub Actions run of [`LINUX_CHECK`] on that
    /// commit carries exactly one: a failed run counts, as its push needs its binaries all the same.
    async fn plan(&self, sha: &str) -> Result<Option<Plan>> {
        if let Some(plan) = self.settings.memory().plans.get(sha) {
            return Ok(Some(plan.clone()));
        }
        let repository = &self.settings.repository;
        let runs = check_runs(self.api, &self.token, repository, sha, LINUX_CHECK).await?;
        let [run] = runs.as_slice() else {
            return Ok(None);
        };
        let Some(id) = run.id.filter(|_| {
            run.app_slug.as_deref() == Some(CHECK_APP)
                && run.head_sha.as_deref() == Some(sha)
                && run.status.as_deref() == Some("completed")
        }) else {
            return Ok(None);
        };
        let path = format!("{}/check-runs/{id}/annotations", repository.path());
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        let annotations = ok_json(&reply)?;
        let annotations = annotations.as_array().ok_or(GitHubError::Unavailable)?;
        let mut plans = annotations
            .iter()
            .filter(|annotation| annotation["title"] == TITLE)
            .map(|annotation| Plan::parse(annotation["message"].as_str()?));
        let (Some(Some(plan)), None) = (plans.next(), plans.next()) else {
            return Ok(None);
        };
        let mut memory = self.settings.memory();
        if memory.plans.len() >= CACHED {
            memory.plans.clear();
        }
        memory.plans.insert(sha.to_owned(), plan.clone());
        Ok(Some(plan))
    }
}

#[cfg(test)]
mod tests;
