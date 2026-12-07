//! Deployment source evidence, read by the Gateway from GitHub's REST API (`ORBIT_GITHUB_API_URL`), so the Gateway needs
//! no `git` binary:
//!
//! - [`head`]: a branch's head (`GET /repos/{owner}/{name}/git/ref/heads/{branch}`), Orbit's `RemoteBranchHeads`.
//! - [`commits`]: up to 20 first-parent commits from the head back to a base, each with whether it descends from the
//!   base (Orbit's `ReadDeploymentSourceAction::commits`).
//! - [`checks`]: the newest check runs of one name on one commit (`ReadDeploymentSourceAction::checks`).
//!
//! Credentials follow Orbit's `RepositoryReadAccess`: a `github_app` Project reads with an installation token of the
//! stored GitHub App when the App is installed on the repository, holding only the read permission the call needs;
//! without an App or its installation the read goes without a credential, so a public repository stays readable and
//! a private one fails with the read's own code. A repository that is not on github.com, or a `gh_cli` Project (the
//! Gateway has no GitHub CLI login), cannot be read. No token reaches a log or an error.

use laravel::http::client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::projects::Project;
use crate::github::{
    self, GitHubError,
    checks::{RequiredCheck, RequiredCheckState},
    repository::Repository,
};

/// The most commits a candidate list holds, and the most a read scans (Orbit's `CandidateLimit` and page size).
pub const CANDIDATES: usize = 20;
const SCAN: usize = 100;

/// Why a source read failed, with Orbit's codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceError {
    /// `source.head_unavailable`: the branch head could not be read.
    HeadUnavailable(String),
    /// `instance.auto_deploy_gate_unreadable`: the Project is not read through the GitHub App from github.com.
    GateUnreadable,
    /// `instance.auto_deploy_gate_unavailable`: GitHub did not answer.
    GateUnavailable(String),
}

impl SourceError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::HeadUnavailable(_) => "source.head_unavailable",
            Self::GateUnreadable => "instance.auto_deploy_gate_unreadable",
            Self::GateUnavailable(_) => "instance.auto_deploy_gate_unavailable",
        }
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeadUnavailable(why) => write!(f, "{}: {why}", self.code()),
            Self::GateUnreadable => write!(
                f,
                "{}: the Project must be read through the GitHub App from github.com",
                self.code()
            ),
            Self::GateUnavailable(why) => write!(f, "{}: {why}", self.code()),
        }
    }
}

fn is_commit(c: &str) -> bool {
    matches!(c.len(), 40 | 64) && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The Project's github.com repository, when it is read through the GitHub App.
fn repository(p: &Project) -> Result<Repository, SourceError> {
    let identity = p.repository_identity.as_deref().unwrap_or_default();
    match identity.strip_prefix("github.com/") {
        Some(path) if p.source_access == "github_app" => {
            Repository::parse(path).map_err(|_| SourceError::GateUnreadable)
        }
        _ => Err(SourceError::GateUnreadable),
    }
}

/// A cached installation token of the stored App with read `permission` on the repository; `Ok(None)` when no App is
/// stored or it is not installed on the repository, so a public repository stays readable. Any other failure surfaces
/// as an error instead of falling back to an unauthenticated read.
async fn token(
    api: &str,
    repository: &Repository,
    permission: &str,
) -> Result<Option<String>, String> {
    let credentials = match github::Credentials::stored().await {
        Ok(credentials) => credentials,
        Err(GitHubError::Missing) => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    match github::cache::cached_read_token(api, &credentials, repository, permission).await {
        Ok(token) => Ok(Some(token)),
        Err(GitHubError::NotInstalled) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

/// A GET of GitHub's API using `token` when present. Drops cached credentials for `repository` when an authenticated
/// read fails so the next read asks GitHub again.
async fn get_with_token(
    api: &str,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
) -> Result<(u16, Value), String> {
    let mut req = client::get(format!("{}{path}", api.trim_end_matches('/')))
        .accept("application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .user_agent("orbit-gateway");
    if let Some(t) = token {
        req = req.token(t);
    }
    let res = match req.await {
        Ok(res) => res,
        Err(e) => {
            if token.is_some() {
                github::cache::forget_current(api, repository).await;
            }
            return Err(format!("GitHub: {}", redact_error(&e)));
        }
    };
    let status = res.status().as_u16();
    if status != 200 && token.is_some() {
        github::cache::forget_current(api, repository).await;
    }
    Ok((status, res.json().unwrap_or(Value::Null)))
}

/// A GET of GitHub's API with a cached read token for `permission` when the App covers the repository.
async fn get(
    api: &str,
    repository: &Repository,
    permission: &str,
    path: &str,
) -> Result<(u16, Value), String> {
    let token = token(api, repository, permission).await?;
    get_with_token(api, repository, token.as_deref(), path).await
}

async fn get_ok_with_token(
    api: &str,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
) -> Result<Value, SourceError> {
    match get_with_token(api, repository, token, path).await {
        Ok((200, body)) => Ok(body),
        Ok((status, _)) => Err(SourceError::GateUnavailable(format!(
            "GitHub answered {status}"
        ))),
        Err(e) => Err(SourceError::GateUnavailable(e)),
    }
}

/// The head of `branch` of the Project's repository, a full commit id.
pub async fn head(api: &str, p: &Project, branch: &str) -> Result<String, SourceError> {
    let unavailable = SourceError::HeadUnavailable;
    let repository = repository(p).map_err(|_| {
        unavailable(
            "the Gateway reads heads of github.com repositories read through the GitHub App".into(),
        )
    })?;
    let path = format!(
        "/repos/{}/{}/git/ref/heads/{branch}",
        repository.owner, repository.name
    );
    match get(api, &repository, "contents", &path).await {
        Ok((200, body)) => body["object"]["sha"]
            .as_str()
            .filter(|sha| is_commit(sha) && body["object"]["type"] == "commit")
            .map(str::to_owned)
            .ok_or_else(|| unavailable(format!("refs/heads/{branch} names no commit"))),
        Ok((404, _)) => Err(unavailable(format!(
            "the repository has no branch {branch}, or it cannot be read"
        ))),
        Ok((status, _)) => Err(unavailable(format!("GitHub answered {status}"))),
        Err(e) => Err(unavailable(e)),
    }
}

/// A client error's kind without its URL or headers.
fn redact_error(e: &client::Error) -> &'static str {
    if e.is_timeout() {
        "timed out"
    } else {
        "unreachable"
    }
}

/// One first-parent commit on the branch, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<String>,
    /// Whether the commit descends from the base.
    pub descends: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Commits {
    pub head: String,
    pub commits: Vec<Commit>,
    /// The walk reached the base.
    pub reached_base: bool,
    /// The walk stopped before the base at the scan or candidate limit.
    pub truncated: bool,
}

#[derive(Deserialize)]
struct Row {
    sha: String,
    parents: Vec<Parent>,
}

#[derive(Deserialize)]
struct Parent {
    sha: String,
}

/// The branch's first-parent commits from its head back to `base` (exclusive), at most [`CANDIDATES`], each checked to
/// descend from `base`.
pub async fn commits(
    api: &str,
    p: &Project,
    branch: &str,
    base: &str,
) -> Result<Commits, SourceError> {
    let repository = repository(p)?;
    let token = token(api, &repository, "contents")
        .await
        .map_err(SourceError::GateUnavailable)?;
    let repo = format!("{}/{}", repository.owner, repository.name);
    let rows: Vec<Row> = serde_json::from_value(
        get_ok_with_token(
            api,
            &repository,
            token.as_deref(),
            &format!("/repos/{repo}/commits?sha={branch}&per_page={SCAN}"),
        )
        .await?,
    )
    .map_err(|_| SourceError::GateUnavailable("GitHub answered unexpected commits".into()))?;
    let head = rows.first().map(|r| r.sha.clone()).ok_or_else(|| {
        SourceError::GateUnavailable("the deployment branch has no commits".into())
    })?;
    let mut out = Commits {
        head: head.clone(),
        commits: Vec::new(),
        reached_base: head == base,
        truncated: false,
    };
    let mut at = rows.first();
    while let Some(row) = at {
        if row.sha == base {
            out.reached_base = true;
            break;
        }
        if out.commits.len() == CANDIDATES {
            out.truncated = true;
            break;
        }
        let compare = get_ok_with_token(
            api,
            &repository,
            token.as_deref(),
            &format!("/repos/{repo}/compare/{base}...{}", row.sha),
        )
        .await?;
        let descends = matches!(compare["status"].as_str(), Some("ahead" | "identical"));
        out.commits.push(Commit {
            sha: row.sha.clone(),
            parents: row.parents.iter().map(|p| p.sha.clone()).collect(),
            descends,
        });
        let Some(parent) = row.parents.first() else {
            break;
        };
        if parent.sha == base {
            out.reached_base = true;
            break;
        }
        at = rows.iter().find(|r| r.sha == parent.sha);
        if at.is_none() {
            out.truncated = true;
        }
    }
    Ok(out)
}

/// What a commit's gate says: passed, still running (or not started), or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Passed,
    Pending,
    Failed,
}

impl From<RequiredCheckState> for Gate {
    fn from(state: RequiredCheckState) -> Self {
        match state {
            RequiredCheckState::Passed => Self::Passed,
            RequiredCheckState::Pending | RequiredCheckState::Missing => Self::Pending,
            RequiredCheckState::Failed => Self::Failed,
        }
    }
}

fn check_error(e: GitHubError) -> SourceError {
    match e {
        GitHubError::Missing | GitHubError::NotInstalled | GitHubError::Key => {
            SourceError::GateUnreadable
        }
        other => SourceError::GateUnavailable(other.to_string()),
    }
}

/// A cached `checks: read` token for `p`'s repository, reused across every candidate of one walk.
pub async fn checks_token(api: &str, p: &Project) -> Result<String, SourceError> {
    let repository = repository(p)?;
    github::checks::checks_token(api, &repository)
        .await
        .map_err(check_error)
}

/// Like [`checks`], reusing a `checks: read` `token` already minted for this walk.
pub async fn checks_with_token(
    api: &str,
    p: &Project,
    token: &str,
    commit: &str,
    gate: &str,
) -> Result<RequiredCheck, SourceError> {
    let repository = repository(p)?;
    github::checks::required_check_with_token(api, token, &repository, commit, gate)
        .await
        .map_err(check_error)
}

/// The Required check `gate` on `commit`, through the stored GitHub App (`github::checks::required_check`): every run
/// of that name must come from GitHub Actions and pass on that commit. Without the App, or with the App not installed
/// on the repository, the gate cannot be read.
pub async fn checks(
    api: &str,
    p: &Project,
    commit: &str,
    gate: &str,
) -> Result<RequiredCheck, SourceError> {
    let repository = repository(p)?;
    let identity = format!("{}/{}", repository.owner, repository.name);
    github::checks::required_check(api, &identity, commit, gate)
        .await
        .map_err(check_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const API: &str = "https://api.github.test";

    fn project(access: &str, identity: &str) -> Project {
        Project {
            id: 1,
            name: "shop".into(),
            slug: "shop".into(),
            code: "SHO".into(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://{identity}")),
            repository_identity: Some(identity.into()),
            source_access: access.into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn sha(n: u8) -> String {
        format!("{n:0>40}")
    }

    /// The head comes from GitHub's refs API, so the Gateway needs no `git`; without a stored App it reads the public
    /// repository without a credential.
    #[laravel::test(app = crate::app::testing)]
    async fn a_branch_head_comes_from_the_refs_api() {
        let p = project("github_app", "github.com/a/shop");
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(7)}}),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/gone",
                client::response().status(404),
            );
        assert_eq!(head(API, &p, "main").await.unwrap(), sha(7));
        http.assert_sent(|r| r.header("authorization").is_none());
        let err = head(API, &p, "gone").await.unwrap_err();
        assert_eq!(err.code(), "source.head_unavailable");
        for (access, identity) in [
            ("gh_cli", "github.com/a/shop"),
            ("github_app", "gitlab.com/a/shop"),
        ] {
            let err = head(API, &project(access, identity), "main")
                .await
                .unwrap_err();
            assert_eq!(err.code(), "source.head_unavailable");
        }
    }

    #[test]
    fn only_github_app_projects_on_github_are_read() {
        let r = repository(&project("github_app", "github.com/a/shop")).unwrap();
        assert_eq!((r.owner.as_str(), r.name.as_str()), ("a", "shop"));
        for (access, identity) in [
            ("gh_cli", "github.com/a/shop"),
            ("github_app", "gitlab.com/a/shop"),
        ] {
            assert_eq!(
                repository(&project(access, identity)).unwrap_err(),
                SourceError::GateUnreadable
            );
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn commits_walk_first_parents_back_to_the_base() {
        let p = project("github_app", "github.com/a/shop");
        let rows = json!([
            {"sha": sha(3), "parents": [{"sha": sha(2)}, {"sha": sha(9)}]},
            {"sha": sha(9), "parents": [{"sha": sha(1)}]},
            {"sha": sha(2), "parents": [{"sha": sha(1)}]},
            {"sha": sha(1), "parents": []},
        ]);
        let _http = client::fake()
            .with("api.github.test/repos/a/shop/commits?*", rows)
            .with(
                "api.github.test/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            );
        let c = commits(API, &p, "main", &sha(1)).await.unwrap();
        assert_eq!(c.head, sha(3));
        let walked: Vec<&str> = c.commits.iter().map(|c| c.sha.as_str()).collect();
        assert_eq!(walked, [sha(3), sha(2)]);
        assert!(c.reached_base && !c.truncated && c.commits[0].descends);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_github_error_is_unavailable_and_a_gate_needs_the_app() {
        let p = project("github_app", "github.com/a/shop");
        let _http = client::fake().with("api.github.test/*", client::response().status(502));
        let err = commits(API, &p, "main", &sha(1)).await.unwrap_err();
        assert_eq!(err.code(), "instance.auto_deploy_gate_unavailable");
        // No App is stored: the Required check cannot be read.
        let err = checks(API, &p, &sha(3), "ci").await.unwrap_err();
        assert_eq!(err, SourceError::GateUnreadable);
    }

    #[test]
    fn a_missing_check_waits_and_a_foreign_or_failed_one_fails() {
        assert_eq!(Gate::from(RequiredCheckState::Passed), Gate::Passed);
        assert_eq!(Gate::from(RequiredCheckState::Missing), Gate::Pending);
        assert_eq!(Gate::from(RequiredCheckState::Pending), Gate::Pending);
        assert_eq!(Gate::from(RequiredCheckState::Failed), Gate::Failed);
    }

    async fn store_test_app() {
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
                chrono::Utc::now(),
            )
            .await
            .unwrap()
        );
    }

    fn minted_token(token: &str, permission: &str) -> Value {
        json!({
            "token": token,
            "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(59)).to_rfc3339(),
            "permissions": {permission: "read", "metadata": "read"},
        })
    }

    #[laravel::test(app = crate::app::testing)]
    async fn cached_reads_reuse_installation_and_token_and_drop_on_failure() {
        store_test_app().await;
        let p = project("github_app", "github.com/a/shop");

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
                    .push(minted_token("ghs_first", "contents"))
                    .push(client::response().status(500)),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(7)}}),
            )
            .prevent_stray_requests();
        assert_eq!(head(API, &p, "main").await.unwrap(), sha(7));
        assert_eq!(head(API, &p, "main").await.unwrap(), sha(7));
        // 1 installation lookup + 1 token mint + 2 branch-head reads.
        http.assert_sent_count(4);
        http.assert_sent(|r| {
            r.url().ends_with("/git/ref/heads/main")
                && r.header("authorization") == Some("Bearer ghs_first")
        });
        drop(http);

        // A failed authenticated read drops the cached installation and token.
        let _http = client::fake()
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                client::response().status(401),
            )
            .prevent_stray_requests();
        assert_eq!(
            head(API, &p, "main").await.unwrap_err().code(),
            "source.head_unavailable"
        );
        drop(_http);

        // The next read resolves the installation and mints a new token.
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                json!({"id": 9}),
            )
            .with(
                "api.github.test/app/installations/9/access_tokens",
                minted_token("ghs_second", "contents"),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(8)}}),
            )
            .prevent_stray_requests();
        assert_eq!(head(API, &p, "main").await.unwrap(), sha(8));
        http.assert_sent_count(3);
        http.assert_sent(|r| {
            r.url().ends_with("/git/ref/heads/main")
                && r.header("authorization") == Some("Bearer ghs_second")
        });
    }

    #[laravel::test(app = crate::app::testing)]
    async fn token_failures_surface_as_errors_without_unauthenticated_fallback() {
        store_test_app().await;
        let p = project("github_app", "github.com/a/shop");

        // Installation lookup failure must fail head() without an unauthenticated read.
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                client::response().status(500),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(7)}}),
            )
            .prevent_stray_requests();
        assert_eq!(
            head(API, &p, "main").await.unwrap_err().code(),
            "source.head_unavailable"
        );
        http.assert_not_sent(|r| r.url().contains("/git/ref/"));
        drop(http);

        // Access-token mint failure must fail commits() without an unauthenticated read.
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                json!({"id": 8}),
            )
            .with(
                "api.github.test/app/installations/8/access_tokens",
                client::response().status(500),
            )
            .with("api.github.test/repos/a/shop/commits?*", json!([]))
            .prevent_stray_requests();
        assert_eq!(
            commits(API, &p, "main", &sha(1)).await.unwrap_err().code(),
            "instance.auto_deploy_gate_unavailable"
        );
        http.assert_not_sent(|r| r.url().contains("/commits"));
        drop(http);

        // App not installed on this repository (404) still allows reading a public repository unauthenticated.
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/installation",
                client::response().status(404),
            )
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/main",
                json!({"ref": "refs/heads/main", "object": {"type": "commit", "sha": sha(7)}}),
            )
            .prevent_stray_requests();
        assert_eq!(head(API, &p, "main").await.unwrap(), sha(7));
        http.assert_sent(|r| {
            r.url().ends_with("/git/ref/heads/main") && r.header("authorization").is_none()
        });
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_twenty_candidate_commits_walk_mints_one_installation_and_one_token() {
        store_test_app().await;
        let p = project("github_app", "github.com/a/shop");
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
                    .push(minted_token("ghs_walk", "contents"))
                    .push(client::response().status(500)),
            )
            .with("api.github.test/repos/a/shop/commits?*", json!(rows))
            .with(
                "api.github.test/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            )
            .prevent_stray_requests();
        let walked = commits(API, &p, "main", &sha(1)).await.unwrap();
        assert_eq!(walked.commits.len(), CANDIDATES);
        assert!(walked.reached_base);
        // 1 installation lookup + 1 contents token mint + 1 commits list + 20 compares.
        http.assert_sent_count(23);
        http.assert_sent(|r| {
            r.url().contains("/compare/") && r.header("authorization") == Some("Bearer ghs_walk")
        });
    }
}
