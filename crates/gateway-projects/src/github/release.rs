mod assets;

pub use assets::{Binary, Download, Platform};

use std::collections::HashSet;
use std::time::Duration;

use laravel::http::client::reqwest::Method;

use super::checks::{RequiredCheckState, check_runs, valid_check_name, valid_sha};
use super::repository::{
    Commit, FirstParents, first_parents, repository_installation, repository_read_token,
};
use super::{Credentials, GitHubError, PAGE_SIZE, Repository, Result, ok_json, request, send};

pub const DEFAULT_REPOSITORY: &str = "hardimpactdev/orbit";
pub const DEFAULT_CHECK: &str = "Required checks";
pub const BRANCH: &str = "main";
pub const BUILDS_TAG: &str = "builds-main";
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug)]
pub struct Settings {
    repository: Repository,
    pub check: String,
}

impl Settings {
    pub fn new(repository: &str, check: String) -> Result<Self> {
        if !valid_check_name(&check) {
            return Err(GitHubError::Invalid("check name"));
        }
        Ok(Self {
            repository: Repository::parse(repository)?,
            check,
        })
    }

    pub fn matches_repository(&self, repository: &str) -> bool {
        repository.split_once('/').is_some_and(|(owner, name)| {
            self.repository.owner.eq_ignore_ascii_case(owner)
                && self.repository.name.eq_ignore_ascii_case(name)
        })
    }

    pub async fn inspect(
        &self,
        api: &str,
        deployed: &str,
        failed: &HashSet<String>,
    ) -> Result<Inspection> {
        Source::open(self, api)
            .await?
            .inspect(deployed, failed)
            .await
    }

    /// The newest first-parent commit on main with a verified check result and an agent build.
    pub async fn latest_green_agent(&self, api: &str) -> Result<Option<String>> {
        self.newer_green_agent(api, None).await
    }

    /// Finds the newest green agent build that advances the last rolled-out commit.
    pub async fn newer_green_agent(
        &self,
        api: &str,
        previous: Option<&str>,
    ) -> Result<Option<String>> {
        let source = &Source::open(self, api).await?;
        let commits = source.commits().await?;
        let builds = assets::Builds::open(self, api, source.token.clone()).await?;
        let has_agent = |sha: &str| builds.contains(Binary::Agent(Platform::LinuxX86_64), sha);
        let passed = |sha: String| async move { source.passed(&sha).await };
        if let Some(previous) = previous {
            Ok(newest_green(
                &commits,
                previous,
                &HashSet::new(),
                has_agent,
                passed,
                |sha| async move { source.descends_from(&sha, previous).await },
            )
            .await?
            .green)
        } else {
            first_green(
                release_candidates(&commits, "")?.candidates,
                has_agent,
                passed,
            )
            .await
        }
    }

    pub async fn manual_is_older(&self, api: &str, target: &str, current: &str) -> Result<bool> {
        let source = Source::open(self, api).await?;
        if source.descends_from(current, target).await? {
            return Ok(true);
        }
        Ok(source
            .inspect(target, &HashSet::new())
            .await?
            .green
            .is_some())
    }
}

struct Source<'a> {
    settings: &'a Settings,
    api: &'a str,
    token: String,
}

async fn token(settings: &Settings, api: &str, permissions: &[&str]) -> Result<String> {
    let credentials = Credentials::stored().await?;
    let installation = repository_installation(api, &credentials, &settings.repository).await?;
    repository_read_token(
        api,
        &credentials,
        installation,
        &settings.repository,
        permissions,
    )
    .await
}

impl<'a> Source<'a> {
    async fn open(settings: &'a Settings, api: &'a str) -> Result<Self> {
        Ok(Self {
            settings,
            api,
            token: token(settings, api, &["contents", "checks"]).await?,
        })
    }

    async fn commits(&self) -> Result<Vec<Commit>> {
        let path = format!("{}/commits", self.settings.repository.path());
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query([("sha", format!("refs/heads/{BRANCH}"))])
                .query([("per_page", PAGE_SIZE)]),
        )
        .await?;
        serde_json::from_value(ok_json(&reply)?).map_err(|_| GitHubError::Unavailable)
    }

    async fn inspect(&self, deployed: &str, failed: &HashSet<String>) -> Result<Inspection> {
        let commits = self.commits().await?;
        let builds = &assets::Builds::open(self.settings, self.api, self.token.clone()).await?;
        newest_green(
            &commits,
            deployed,
            failed,
            |sha| builds.contains(Binary::Gateway, sha),
            |sha| async move { self.passed(&sha).await },
            |sha| async move { self.descends_from(&sha, deployed).await },
        )
        .await
    }

    async fn passed(&self, sha: &str) -> Result<bool> {
        let runs = check_runs(
            self.api,
            &self.token,
            &self.settings.repository,
            sha,
            &self.settings.check,
        )
        .await?;
        Ok(RequiredCheckState::of(&runs, sha, &self.settings.check) == RequiredCheckState::Passed)
    }

    async fn descends_from(&self, head: &str, base: &str) -> Result<bool> {
        if !valid_sha(head) || !valid_sha(base) {
            return Err(GitHubError::Invalid("commit"));
        }
        let path = format!(
            "{}/compare/{base}...{head}",
            self.settings.repository.path()
        );
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query([("per_page", 1)]),
        )
        .await?;
        let data = ok_json(&reply)?;
        let merge_base = data["merge_base_commit"]["sha"]
            .as_str()
            .filter(|sha| valid_sha(sha));
        if data["base_commit"]["sha"] != base || merge_base.is_none() {
            return Err(GitHubError::Unavailable);
        }
        match data["status"].as_str() {
            Some("ahead") if merge_base == Some(base) => Ok(true),
            Some("behind" | "identical" | "diverged") => Ok(false),
            _ => Err(GitHubError::Unavailable),
        }
    }
}

#[derive(Debug)]
pub struct Inspection {
    pub head: String,
    pub green: Option<String>,
}

/// First-parent candidates come from main. A separate comparison proves strict descent
/// from the live commit, which may be older than the page or a manually deployed side commit.
async fn newest_green<P, D>(
    commits: &[Commit],
    deployed: &str,
    failed: &HashSet<String>,
    has_artifact: impl Fn(&str) -> bool,
    passed: impl FnMut(String) -> P,
    descends: impl FnOnce(String) -> D,
) -> Result<Inspection>
where
    P: Future<Output = Result<bool>> + Send,
    D: Future<Output = Result<bool>> + Send,
{
    let walk = release_candidates(commits, deployed)?;
    let green = match first_green(
        walk.candidates,
        |sha| !failed.contains(sha) && has_artifact(sha),
        passed,
    )
    .await?
    {
        Some(sha) if descends(sha.clone()).await? => Some(sha),
        _ => None,
    };
    Ok(Inspection {
        head: walk.head.into(),
        green,
    })
}

fn release_candidates<'a>(commits: &'a [Commit], base: &str) -> Result<FirstParents<'a>> {
    let mut seen = HashSet::new();
    for commit in commits {
        if !valid_sha(&commit.sha)
            || commit.parents.iter().any(|parent| !valid_sha(&parent.sha))
            || !seen.insert(commit.sha.as_str())
        {
            return Err(GitHubError::Unavailable);
        }
    }
    first_parents(commits, base).ok_or(GitHubError::Unavailable)
}

async fn first_green<P>(
    candidates: Vec<&Commit>,
    has_artifact: impl Fn(&str) -> bool,
    mut passed: impl FnMut(String) -> P,
) -> Result<Option<String>>
where
    P: Future<Output = Result<bool>> + Send,
{
    for commit in candidates {
        if has_artifact(&commit.sha) && passed(commit.sha.clone()).await? {
            return Ok(Some(commit.sha.clone()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::repository::Parent;

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const SIDE: &str = "2222222222222222222222222222222222222222";
    const FAILED: &str = "3333333333333333333333333333333333333333";
    const GREEN: &str = "4444444444444444444444444444444444444444";
    const DEPLOYED: &str = "5555555555555555555555555555555555555555";

    #[tokio::test]
    async fn agent_release_skips_side_commits_missing_builds_and_failed_checks() {
        let commits = [
            Commit {
                sha: HEAD.into(),
                parents: vec![Parent { sha: FAILED.into() }, Parent { sha: SIDE.into() }],
            },
            Commit {
                sha: SIDE.into(),
                parents: vec![],
            },
            Commit {
                sha: FAILED.into(),
                parents: vec![Parent { sha: GREEN.into() }],
            },
            Commit {
                sha: GREEN.into(),
                parents: vec![],
            },
        ];
        let mut checked = Vec::new();
        let result = first_green(
            release_candidates(&commits, "").unwrap().candidates,
            |sha| sha != HEAD,
            |sha| {
                let passed = sha != FAILED;
                checked.push(sha);
                std::future::ready(Ok(passed))
            },
        )
        .await
        .unwrap();
        assert_eq!(result.as_deref(), Some(GREEN));
        assert_eq!(checked, [FAILED, GREEN]);
    }

    #[tokio::test]
    async fn selects_the_newest_green_first_parent_descendant() {
        let commit = |sha: &str, parents: &[&str]| Commit {
            sha: sha.to_owned(),
            parents: parents
                .iter()
                .map(|sha| Parent { sha: (*sha).into() })
                .collect(),
        };
        let commits = [
            commit(HEAD, &[FAILED, SIDE]),
            commit(SIDE, &[DEPLOYED]),
            commit(FAILED, &[GREEN]),
            commit(GREEN, &[DEPLOYED]),
            commit(DEPLOYED, &[]),
        ];
        for (ancestry, expected) in [(true, Some(GREEN)), (false, None)] {
            let mut checked = Vec::new();
            let green = newest_green(
                &commits,
                DEPLOYED,
                &HashSet::from([FAILED.into()]),
                |sha| sha != HEAD,
                |sha| {
                    checked.push(sha);
                    std::future::ready(Ok(true))
                },
                |sha| async move {
                    assert_eq!(sha, GREEN);
                    Ok(ancestry)
                },
            )
            .await
            .unwrap();
            assert_eq!(green.head, HEAD);
            assert_eq!(green.green.as_deref(), expected);
            assert_eq!(checked, [GREEN]);
        }
    }

    #[tokio::test]
    async fn stops_at_the_serving_commit_even_when_an_older_commit_is_green() {
        let commits = [
            Commit {
                sha: DEPLOYED.into(),
                parents: vec![Parent { sha: GREEN.into() }],
            },
            Commit {
                sha: GREEN.into(),
                parents: vec![],
            },
        ];
        let selection = newest_green(
            &commits,
            DEPLOYED,
            &HashSet::new(),
            |_| panic!("no artifact should be checked"),
            |_| async { panic!("no commit should be checked") },
            |_| async { panic!("no commit should be compared") },
        )
        .await
        .unwrap();
        assert_eq!(selection.green, None);
    }
}
