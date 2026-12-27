//! What each push to main needs deployed, from the release plan CI records on the commit itself.
//!
//! The job behind [`LINUX_CHECK`] writes the push's plan as an annotation on its own check run: the commit main was at
//! before (`base`) and the binaries that changed since (`releases`), without those the push only builds because an earlier
//! one left them unpublished: that earlier push names them itself. GitHub keeps it with the commit. builds-main is no such record: it keeps 20 builds per binary, so a build that is missing there says nothing
//! about whether a commit needed one, and nothing here looks at it.
//!
//! What cannot be read, such as a commit from before the plan was recorded, is unknown, and unknown is never deployed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use laravel::http::client::reqwest::Method;
use serde::Deserialize;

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
}

/// One push's plan: it covers every commit after `base` up to the commit that carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    base: String,
    needs: Needs,
}

/// The plans read so far. A recorded plan never changes; a missing one may still come and is not kept.
pub(super) type Cache = Arc<Mutex<HashMap<String, Plan>>>;

/// How many plans stay in memory, far more than one deployment spans.
const CACHED: usize = 1000;

#[derive(Deserialize)]
struct Recorded {
    base: String,
    releases: Vec<String>,
}

impl Plan {
    /// `None` for anything but exactly what CI writes, a binary this Hub does not know included.
    fn parse(message: &str) -> Option<Self> {
        let recorded: Recorded = serde_json::from_str(message).ok()?;
        let mut needs = Needs::default();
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
    /// that a push needs does not end the walk: [`Self::needs`] answers for each merge.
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

    /// What the push that brought `commit` to main needs deployed. `None` when its plan cannot be read.
    pub async fn needs(&self, api: &str, commit: &str) -> Result<Option<Needs>> {
        if let Some(plan) = self.cached(commit) {
            return Ok(Some(plan.needs));
        }
        let source = Source::open(self, api).await?;
        if let Some(plan) = source.plan(commit).await? {
            return Ok(Some(plan.needs));
        }
        // It may have landed in one push with later commits, whose plan then starts at or before its parent.
        let rows = source.commits(&format!("refs/heads/{BRANCH}")).await?;
        let Some(mut since) = first_parents(rows, commit) else {
            return Ok(None);
        };
        since.reverse();
        for (index, sha) in since.iter().take(MAX_PUSH - 1).enumerate() {
            if let Some(plan) = source.plan(sha).await? {
                let after = plan.base == commit || since[..index].contains(&plan.base);
                return Ok((!after).then_some(plan.needs));
            }
        }
        Ok(None)
    }

    fn cached(&self, sha: &str) -> Option<Plan> {
        self.plans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(sha)
            .cloned()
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
        if let Some(plan) = self.settings.cached(sha) {
            return Ok(Some(plan));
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
        let mut cache = self
            .settings
            .plans
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CACHED {
            cache.clear();
        }
        cache.insert(sha.to_owned(), plan.clone());
        Ok(Some(plan))
    }
}

#[cfg(test)]
mod tests;
