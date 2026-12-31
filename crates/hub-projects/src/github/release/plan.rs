//! What each commit on main needs deployed, from the release plan CI records on the push that brought it.
//!
//! The job behind [`LINUX_CHECK`] writes the push's plan as an annotation on its own check run: the commit main was at
//! before (`base`) and an entry for each first parent since (`commits`), which are several when a merge queue lands a
//! batch. An entry names the binaries that commit changed (`releases`), without those the push only builds because an
//! earlier one left them unpublished, and the shipped runtimes it changed that no Hub release or fleet rollout deploys
//! (`other_runtimes`), such as the Conn Server. Each merge answers for its own entry alone. GitHub keeps the annotation
//! with the commit. builds-main is no such record: it keeps 20 builds per binary, so a build that is missing there says
//! nothing about whether a commit needed one, and nothing here looks at it.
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
use super::super::{PAGE_SIZE, ok_json, request};
use super::{BRANCH, GitHubError, LINUX_CHECK, Result, Settings, Source, send_cached};

/// The annotation's title in `.github/workflows/ci.yml`.
const TITLE: &str = "Linux release plan";
/// The most commits a merge queue lands in one push (`MAX_BATCH_STEPS` in `tools/ci-plan/github.py`). Only the last one
/// has a plan, which covers the others.
const MAX_PUSH: usize = 8;

/// What a commit needs deployed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    pub hub: bool,
    pub agent: bool,
    /// `orbit-dns` or `orbit-bus`: a server the node that holds its role takes when it converges for a Hub.
    pub server: bool,
    /// A runtime the Hub does not deploy, or one CI could not name. When a commit needs only this (and no Hub,
    /// Agent, `orbit-dns` or `orbit-bus` runtime), a Hub release records it `untracked` instead of verifying or blaming it.
    pub other: bool,
}

/// One push's plan: each commit after `base`, oldest first, up to the one that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    base: String,
    commits: Vec<(String, Needs)>,
}

/// What a lookup of the plan on one commit found.
enum Lookup {
    Found(Plan),
    /// The commit carries no plan, or not yet.
    Missing,
    /// Too many lookups for now ([`LOOKUPS`]).
    Later,
}

/// What was read so far.
pub(super) type Cache = Arc<Mutex<Memory>>;

/// How many plans stay in memory.
const CACHED: usize = 10_000;
/// How long a commit without a plan is not looked up again, once enough later pushes finished to have named it.
const UNKNOWN_FOR: Duration = Duration::from_secs(60 * 60);
/// How many commits are looked up at GitHub in each [`LOOKUP_WINDOW`], for whatever reason. A Hub that just started knows
/// none of the undeployed merges; it learns them over several reports instead of spending the App's rate limit on one.
const LOOKUPS: usize = 60;
const LOOKUP_WINDOW: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
pub(super) struct Memory {
    /// By the commit that carries it. A recorded plan never changes. A missing one may still come and is not kept here.
    plans: HashMap<String, Plan>,
    /// Every commit of those plans. One that is here and not above landed in a batch and never gets a plan of its own.
    needs: HashMap<String, Needs>,
    /// The commits no plan covers, and when that was found.
    unknown: HashMap<String, Instant>,
    /// When the current window began, and its lookups.
    lookups: Option<(Instant, usize)>,
}

impl Memory {
    /// The lookups made in the window that is open now, and when it began.
    fn window(&self) -> (Instant, usize) {
        let now = Instant::now();
        self.lookups
            .filter(|(began, _)| now.duration_since(*began) < LOOKUP_WINDOW)
            .unwrap_or((now, 0))
    }

    fn may_look_up(&self) -> bool {
        self.window().1 < LOOKUPS
    }

    /// Counts one more lookup. `false` when there may be none now.
    fn count_lookup(&mut self) -> bool {
        let (began, count) = self.window();
        if count >= LOOKUPS {
            return false;
        }
        self.lookups = Some((began, count + 1));
        true
    }

    fn remember(&mut self, tip: &str, plan: &Plan) {
        if self.needs.len() >= CACHED {
            self.plans.clear();
            self.needs.clear();
        }
        self.needs.extend(plan.commits.iter().cloned());
        self.plans.insert(tip.to_owned(), plan.clone());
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
    commits: Vec<RecordedCommit>,
}

#[derive(Deserialize)]
struct RecordedCommit {
    sha: String,
    releases: Vec<String>,
    other_runtimes: Vec<String>,
}

impl RecordedCommit {
    fn needs(&self) -> Option<Needs> {
        let mut needs = Needs {
            other: !self.other_runtimes.is_empty(),
            ..Needs::default()
        };
        for release in &self.releases {
            match release.as_str() {
                "orbit-hub" => needs.hub = true,
                "orbit-agent" => needs.agent = true,
                "orbit-dns" | "orbit-bus" => needs.server = true,
                _ => return None,
            }
        }
        valid_sha(&self.sha).then_some(needs)
    }
}

impl Plan {
    /// The plan on commit `tip`. `None` for anything but exactly what CI writes there, a binary this Hub does not know
    /// included.
    fn parse(message: &str, tip: &str) -> Option<Self> {
        let recorded: Recorded = serde_json::from_str(message).ok()?;
        let commits = recorded
            .commits
            .into_iter()
            .map(|commit| commit.needs().map(|needs| (commit.sha, needs)))
            .collect::<Option<Vec<_>>>()?;
        (valid_sha(&recorded.base) && commits.last().is_some_and(|(sha, _)| sha == tip)).then_some(
            Self {
                base: recorded.base,
                commits,
            },
        )
    }
}

impl Settings {
    /// The newest main commit whose Hub is deployed while the Hub serves `hub`: `hub` itself, or a later one that
    /// passed [`LINUX_CHECK`] and [`Self::check`] when no push since `hub` needs another Hub, `orbit-dns` or `orbit-bus`. An Agent
    /// or another runtime that a push needs does not end the walk: [`Self::needs`] answers for each merge.
    pub async fn deployed_through(&self, api: &str, hub: &str) -> Result<String> {
        let source = Source::open(self, api).await?;
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        let since = first_parents(rows, hub).unwrap_or_default();
        let mut deployed = Vec::new();
        let mut at = hub.to_owned();
        // The commits after `at` up to the one looked at, which one push has to explain together.
        let mut push = Vec::new();
        for sha in since.into_iter().rev() {
            push.push(sha.clone());
            let plan = match source.plan(&sha).await? {
                Lookup::Found(plan) => plan,
                Lookup::Missing if push.len() < MAX_PUSH => continue,
                Lookup::Missing | Lookup::Later => break,
            };
            let covers = plan.base == at && plan.commits.iter().map(|(sha, _)| sha).eq(&push);
            if !covers
                || plan
                    .commits
                    .iter()
                    .any(|(_, needs)| needs.hub || needs.server)
            {
                break;
            }
            push.clear();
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

    /// What `commit` itself needs deployed, whatever landed in one push with it. `None` when its entry cannot be read, or
    /// not yet.
    pub async fn needs(&self, api: &str, commit: &str) -> Result<Option<Needs>> {
        {
            let mut memory = self.memory();
            if let Some(needs) = memory.needs.get(commit) {
                return Ok(Some(*needs));
            }
            if memory.is_unknown(commit) || !memory.may_look_up() {
                return Ok(None);
            }
        }
        let source = Source::open(self, api).await?;
        match source.plan(commit).await? {
            Lookup::Found(_) => return Ok(self.known(commit)),
            Lookup::Later => return Ok(None),
            Lookup::Missing => {}
        }
        // It may have landed in one push with later commits. The last of them carries the plan.
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        let Some(since) = first_parents(rows, commit) else {
            self.remember_unknown(commit);
            return Ok(None);
        };
        for sha in since.iter().rev().take(MAX_PUSH - 1) {
            match source.plan(sha).await? {
                Lookup::Found(_) => break,
                Lookup::Later => return Ok(None),
                Lookup::Missing => {}
            }
        }
        let needs = self.known(commit);
        // Close to main's head its own run may only be late.
        if needs.is_none() && since.len() >= MAX_PUSH {
            self.remember_unknown(commit);
        }
        Ok(needs)
    }

    fn known(&self, commit: &str) -> Option<Needs> {
        self.memory().needs.get(commit).copied()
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
    /// The plan recorded on `sha`, from memory or from GitHub. [`Lookup::Missing`] unless exactly one finished GitHub Actions run of [`LINUX_CHECK`] on that
    /// commit carries exactly one: a failed run counts, as its push needs its binaries all the same.
    ///
    /// The one place that asks GitHub for a plan, so every such question counts.
    async fn plan(&self, sha: &str) -> Result<Lookup> {
        {
            let mut memory = self.settings.memory();
            if let Some(plan) = memory.plans.get(sha) {
                return Ok(Lookup::Found(plan.clone()));
            }
            if memory.needs.contains_key(sha) {
                return Ok(Lookup::Missing);
            }
            if !memory.count_lookup() {
                return Ok(Lookup::Later);
            }
        }
        let repository = &self.settings.repository;
        let runs = check_runs(self.api, &self.token, repository, sha, LINUX_CHECK).await?;
        let [run] = runs.as_slice() else {
            return Ok(Lookup::Missing);
        };
        let Some(id) = run.id.filter(|_| {
            run.app_slug.as_deref() == Some(CHECK_APP)
                && run.head_sha.as_deref() == Some(sha)
                && run.status.as_deref() == Some("completed")
        }) else {
            return Ok(Lookup::Missing);
        };
        let path = format!("{}/check-runs/{id}/annotations", repository.path());
        let reply = send_cached(
            repository,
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
            .map(|annotation| Plan::parse(annotation["message"].as_str()?, sha));
        let (Some(Some(plan)), None) = (plans.next(), plans.next()) else {
            return Ok(Lookup::Missing);
        };
        self.settings.memory().remember(sha, &plan);
        Ok(Lookup::Found(plan))
    }
}

#[cfg(test)]
mod tests;
