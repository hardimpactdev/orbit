//! Deployment source evidence, read by the Hub from GitHub's REST API (`ORBIT_GITHUB_API_URL`), so the Hub needs
//! no `git` binary:
//!
//! - [`head`]: a branch's head (`GET /repos/{owner}/{name}/git/ref/heads/{branch}`), Orbit's `RemoteBranchHeads`.
//! - [`commits`]: up to 20 first-parent commits from the head back to a base, each with whether it descends from the
//!   base (Orbit's `ReadDeploymentSourceAction::commits`).
//! - [`checks`]: the newest check runs of one name on one commit (`ReadDeploymentSourceAction::checks`).
//! - [`is_ancestor`]: whether one commit is contained in another (`GET /repos/{owner}/{name}/compare/{a}...{b}`), for
//!   post-merge deployment verification; only with the App's token.
//!
//! Credentials follow Orbit's `RepositoryReadAccess`: a `github_app` Project reads with an installation token of the
//! stored GitHub App when the App is installed on the repository, holding only the read permission the call needs;
//! without an App or its installation the read goes without a credential, so a public repository stays readable and
//! a private one fails with the read's own code. A repository that is not on github.com, or a `gh_cli` Project (the
//! Hub has no GitHub CLI login), cannot be read. No token reaches a log or an error.

use serde::Serialize;
use serde_json::Value;

use crate::AppState;
use crate::db::projects::Project;
use crate::github::{
    self, GitHubError,
    checks::{RequiredCheck, RequiredCheckState},
    read_cache::Permission,
    repository::{Commit as GitHubCommit, Repository, first_parents},
};

/// The most commits a read scans (GitHub's page size).
const SCAN: usize = 100;

/// The most a GitHub answer may hold. A compare of two commits lists up to 300 files with their patches.
const SOURCE_BODY_LIMIT: usize = 32 * 1024 * 1024;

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

/// `value` with every byte but RFC 3986's unreserved ones percent-encoded, so a branch name cannot end a path or a
/// query early (`#`, `?`), add a parameter (`&`), or decode into another name (`%`, `+`).
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// A branch as the path of its ref: each `/`-separated part encoded on its own, as GitHub reads
/// `git/ref/heads/feature/x` for branch `feature/x`.
fn branch_path(branch: &str) -> String {
    branch.split('/').map(encode).collect::<Vec<_>>().join("/")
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

/// An installation token of the stored App with `contents: read` on the repository.
///
/// Returns `Ok(None)` only when no App is stored or it is not installed on `repository`, so public repositories can
/// still be read without a credential. Transient mint or key failures stay errors instead of falling back to
/// unauthenticated GitHub requests and burning the unauthenticated IP quota.
async fn contents_token(
    app_state: &AppState,
    repository: &Repository,
) -> Result<Option<String>, GitHubError> {
    let Ok(cache) = crate::github::read_cache::resolve().await else {
        return Ok(None);
    };
    match cache
        .token(&app_state.github_api, repository, Permission::Contents)
        .await
    {
        Ok(token) => Ok(Some(token)),
        Err(GitHubError::Missing | GitHubError::NotInstalled) => Ok(None),
        Err(error) => Err(error),
    }
}

/// A GET of GitHub's API with the walk's read token when the App gives one. Answers the status and the body.
async fn get(
    app_state: &AppState,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
) -> Result<(u16, Value), String> {
    get_query(app_state, repository, token, path, &[]).await
}

/// [`get`] with `query` pairs, which the client encodes: a value never ends the query or adds a parameter.
async fn get_query(
    app_state: &AppState,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
    query: &[(&str, &str)],
) -> Result<(u16, Value), String> {
    let is_compare = path.contains("/compare/");
    let mut spec = orbit_github_api::RequestSpec::path(
        if is_compare {
            "source.compare"
        } else {
            "source.read"
        },
        reqwest::Method::GET,
        &app_state.github_api,
        path,
    )
    .priority(if is_compare {
        orbit_github_api::Priority::Critical
    } else {
        orbit_github_api::Priority::Background
    })
    .cache(orbit_github_api::CachePolicy::Conditional)
    .body_limit(SOURCE_BODY_LIMIT)
    .query(
        query
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    if let Some(token) = token {
        spec = spec.bearer_token(token);
    }
    let res = orbit_github_api::GitHubApi::resolve_current()
        .await
        .send(spec)
        .await
        .map_err(|e| format!("GitHub: {}", redact_api_error(&e)))?;
    let status = res.status().as_u16();
    if token.is_some()
        && matches!(status, 401 | 403)
        && res.rate_limit().is_none()
        && let Ok(cache) = crate::github::read_cache::resolve().await
    {
        cache.forget(repository);
    }
    Ok((status, res.json().unwrap_or(Value::Null)))
}

async fn get_ok(
    app_state: &AppState,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
) -> Result<Value, SourceError> {
    get_ok_query(app_state, repository, token, path, &[]).await
}

async fn get_ok_query(
    app_state: &AppState,
    repository: &Repository,
    token: Option<&str>,
    path: &str,
    query: &[(&str, &str)],
) -> Result<Value, SourceError> {
    match get_query(app_state, repository, token, path, query).await {
        Ok((200, body)) => Ok(body),
        Ok((status, _)) => Err(SourceError::GateUnavailable(format!(
            "GitHub answered {status}"
        ))),
        Err(e) => Err(SourceError::GateUnavailable(e)),
    }
}

/// The head of `branch` of the Project's repository, a full commit id.
pub async fn head(app_state: &AppState, p: &Project, branch: &str) -> Result<String, SourceError> {
    let unavailable = SourceError::HeadUnavailable;
    let repository = repository(p).map_err(|_| {
        unavailable(
            "the Hub reads heads of github.com repositories read through the GitHub App".into(),
        )
    })?;
    let path = format!(
        "/repos/{}/{}/git/ref/heads/{}",
        repository.owner,
        repository.name,
        branch_path(branch)
    );
    let token = contents_token(app_state, &repository)
        .await
        .map_err(|e| unavailable(e.to_string()))?;
    match get(app_state, &repository, token.as_deref(), &path).await {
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

/// A GitHub API error's kind without its URL or headers.
fn redact_api_error(e: &orbit_github_api::ApiError) -> &'static str {
    match e {
        orbit_github_api::ApiError::RateLimited(_) => "rate limited",
        orbit_github_api::ApiError::Transport { timeout: true } => "timed out",
        orbit_github_api::ApiError::BodyTooLarge { .. } => "response too large",
        _ => "unreachable",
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

/// The branch's first-parent commits from its head back to `base` (exclusive), at most
/// [`crate::github::repository::CANDIDATES`], each checked to descend from `base`.
pub async fn commits(
    app_state: &AppState,
    p: &Project,
    branch: &str,
    base: &str,
) -> Result<Commits, SourceError> {
    let repository = repository(p)?;
    let token = contents_token(app_state, &repository)
        .await
        .map_err(|e| SourceError::GateUnavailable(e.to_string()))?;
    let repo = format!("{}/{}", repository.owner, repository.name);
    let rows: Vec<GitHubCommit> = serde_json::from_value(
        get_ok_query(
            app_state,
            &repository,
            token.as_deref(),
            &format!("/repos/{repo}/commits"),
            &[("sha", branch), ("per_page", &SCAN.to_string())],
        )
        .await?,
    )
    .map_err(|_| SourceError::GateUnavailable("GitHub answered unexpected commits".into()))?;
    let walk = first_parents(&rows, base).ok_or_else(|| {
        SourceError::GateUnavailable("the deployment branch has no commits".into())
    })?;
    let mut out = Commits {
        head: walk.head.to_owned(),
        commits: Vec::with_capacity(walk.candidates.len()),
        reached_base: walk.reached_base,
        truncated: walk.truncated,
    };
    for row in walk.candidates {
        let compare = get_ok(
            app_state,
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
    }
    Ok(out)
}

/// Whether commit `ancestor` is `descendant` or one of its ancestors in the Project's repository, by GitHub's compare
/// of the two. `Some(false)` only when GitHub answers so: the compare is `behind` or `diverged`. `None` whenever it
/// cannot tell: the Project is not read through the GitHub App, no token, GitHub did not answer, or it answered `404`,
/// which also means a commit it has not indexed yet or a repository the token no longer reaches.
pub async fn is_ancestor(
    app_state: &AppState,
    p: &Project,
    ancestor: &str,
    descendant: &str,
) -> Option<bool> {
    if !is_commit(ancestor) || !is_commit(descendant) {
        return None;
    }
    if ancestor == descendant {
        return Some(true);
    }
    let repository = repository(p).ok()?;
    let token = contents_token(app_state, &repository)
        .await
        .ok()
        .flatten()?;
    let path = format!(
        "/repos/{}/{}/compare/{ancestor}...{descendant}",
        repository.owner, repository.name
    );
    match get_query(
        app_state,
        &repository,
        Some(&token),
        &path,
        &[("per_page", "1")],
    )
    .await
    {
        Ok((200, body)) => compare_contains(&body, ancestor),
        _ => None,
    }
}

/// A compare answer from `base`: `ahead` or `identical` contain it, `behind` or `diverged` do not.
fn compare_contains(body: &Value, base: &str) -> Option<bool> {
    if body["base_commit"]["sha"].as_str() != Some(base) {
        return None;
    }
    match body["status"].as_str() {
        Some("ahead" | "identical") => Some(true),
        Some("behind" | "diverged") => Some(false),
        _ => None,
    }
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

/// The Required check `gate` on `commit`, through the stored GitHub App (`github::checks::required_check`): every run
/// of that name must come from GitHub Actions and pass on that commit. Without the App, or with the App not installed
/// on the repository, the gate cannot be read.
pub async fn checks(
    app_state: &AppState,
    p: &Project,
    commit: &str,
    gate: &str,
) -> Result<RequiredCheck, SourceError> {
    let repository = repository(p)?;
    github::checks::required_check(app_state, &repository, commit, gate)
        .await
        .map_err(|e| match e {
            GitHubError::Missing | GitHubError::NotInstalled | GitHubError::Key => {
                SourceError::GateUnreadable
            }
            other => SourceError::GateUnavailable(other.to_string()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::http::client;
    use serde_json::json;

    async fn app_state() -> AppState {
        let mut app_state = AppState::offline().await;
        app_state.github_api = "https://api.github.test".into();
        app_state
    }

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
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: Some("8.5".into()),
            bun_version: None,
            icon: None,
            icon_revision: 0,
            external_domains: Vec::new(),
            egress_allow_domains: Vec::new(),
            app_bundle_ids: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn sha(n: u8) -> String {
        format!("{n:0>40}")
    }

    /// The head comes from GitHub's refs API, so the Hub needs no `git`; without a stored App it reads the public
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
        let app_state = app_state().await;
        assert_eq!(head(&app_state, &p, "main").await.unwrap(), sha(7));
        http.assert_sent(|r| r.header("authorization").is_none());
        let err = head(&app_state, &p, "gone").await.unwrap_err();
        assert_eq!(err.code(), "source.head_unavailable");
        for (access, identity) in [
            ("gh_cli", "github.com/a/shop"),
            ("github_app", "gitlab.com/a/shop"),
        ] {
            let err = head(&app_state, &project(access, identity), "main")
                .await
                .unwrap_err();
            assert_eq!(err.code(), "source.head_unavailable");
        }
    }

    /// A branch name reaches GitHub as itself: `#`, `?`, `+`, `&` and `%` never end the ref path or the commits query
    /// early, add a parameter, or decode into another branch; a `/` stays a path separator of the ref.
    #[laravel::test(app = crate::app::testing)]
    async fn branch_names_are_encoded_in_the_ref_path_and_the_commits_query() {
        let p = project("github_app", "github.com/a/shop");
        let http = client::fake()
            .with(
                "api.github.test/repos/a/shop/git/ref/heads/*",
                json!({"object": {"type": "commit", "sha": sha(7)}}),
            )
            .with(
                "api.github.test/repos/a/shop/commits?*",
                json!([{"sha": sha(3), "parents": [{"sha": sha(1)}]}]),
            )
            .with(
                "api.github.test/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            );
        let app_state = app_state().await;
        let branch = "feat/a+b&per_page=1#x?y%2F";
        assert_eq!(head(&app_state, &p, branch).await.unwrap(), sha(7));
        http.assert_sent(|r| {
            r.url()
                .ends_with("/repos/a/shop/git/ref/heads/feat/a%2Bb%26per_page%3D1%23x%3Fy%252F")
        });
        commits(&app_state, &p, branch, &sha(1)).await.unwrap();
        let sent: Vec<String> = http.sent().iter().map(|r| r.url().to_owned()).collect();
        let listed = sent
            .iter()
            .find(|url| url.contains("/commits?"))
            .expect("a commits read");
        let query = listed.split_once('?').unwrap().1;
        let pairs: Vec<(String, String)> = reqwest::Url::parse(&format!("https://x/?{query}"))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("sha".to_owned(), branch.to_owned()),
                ("per_page".to_owned(), SCAN.to_string())
            ],
            "{listed}"
        );
    }

    #[test]
    fn a_branch_path_encodes_each_part_and_keeps_its_slashes() {
        assert_eq!(branch_path("main"), "main");
        assert_eq!(branch_path("feature/x.y_z-1~2"), "feature/x.y_z-1~2");
        assert_eq!(branch_path("a#b?c"), "a%23b%3Fc");
        assert_eq!(branch_path("a+b&c=d%e f"), "a%2Bb%26c%3Dd%25e%20f");
        assert_eq!(branch_path("ünï"), "%C3%BCn%C3%AF");
    }

    #[test]
    fn a_compare_contains_its_base_only_when_ahead_or_identical() {
        let base = "a".repeat(40);
        let answer = |status: &str| json!({"status": status, "base_commit": {"sha": base}});
        assert_eq!(compare_contains(&answer("ahead"), &base), Some(true));
        assert_eq!(compare_contains(&answer("identical"), &base), Some(true));
        assert_eq!(compare_contains(&answer("behind"), &base), Some(false));
        assert_eq!(compare_contains(&answer("diverged"), &base), Some(false));
        assert_eq!(compare_contains(&answer("unknown"), &base), None);
        assert_eq!(
            compare_contains(
                &json!({"status": "ahead", "base_commit": {"sha": "b".repeat(40)}}),
                &base
            ),
            None
        );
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
        let c = commits(&app_state().await, &p, "main", &sha(1))
            .await
            .unwrap();
        assert_eq!(c.head, sha(3));
        let walked: Vec<&str> = c.commits.iter().map(|c| c.sha.as_str()).collect();
        assert_eq!(walked, [sha(3), sha(2)]);
        assert!(c.reached_base && !c.truncated && c.commits[0].descends);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_github_error_is_unavailable_and_a_gate_needs_the_app() {
        let p = project("github_app", "github.com/a/shop");
        let _http = client::fake().with("api.github.test/*", client::response().status(502));
        let app_state = app_state().await;
        let err = commits(&app_state, &p, "main", &sha(1)).await.unwrap_err();
        assert_eq!(err.code(), "instance.auto_deploy_gate_unavailable");
        // No App is stored: the Required check cannot be read.
        let err = checks(&app_state, &p, &sha(3), "ci").await.unwrap_err();
        assert_eq!(err, SourceError::GateUnreadable);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn only_auth_failures_evict_source_and_check_tokens() {
        use crate::github::{checks::required_check, read_cache};
        use orbit_hub_test_support::github::{TEST_KEY, store_app};

        store_app(TEST_KEY).await;
        let state = app_state().await;
        let repo = Repository::parse("a/shop").unwrap();
        let cache = read_cache::resolve().await.unwrap();
        for (permission, grant) in [
            (Permission::Contents, "contents"),
            (Permission::Checks, "checks"),
        ] {
            cache.clear();
            let http = client::fake()
                .with("*/installation", json!({"id": 5}))
                .with("*/access_tokens", json!({
                    "token": "ghs_read",
                    "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
                    "permissions": {(grant): "read"},
                }))
                .with("*/commits/*", client::sequence().push(404).push(500).push(401).push(403))
                .prevent_stray_requests();
            let read = || cache.token(&state.github_api, &repo, permission);
            for (status, expected_mints) in [(404, 1), (500, 1), (401, 2), (403, 3)] {
                if permission == Permission::Contents {
                    let token = read().await.unwrap();
                    assert_eq!(
                        get(&state, &repo, Some(&token), "/repos/a/shop/commits/main")
                            .await
                            .unwrap()
                            .0,
                        status
                    );
                } else {
                    assert!(required_check(&state, &repo, &sha(1), "CI").await.is_err());
                }
                read().await.unwrap();
                for suffix in ["/installation", "/access_tokens"] {
                    assert_eq!(
                        http.sent()
                            .iter()
                            .filter(|r| r.url().ends_with(suffix))
                            .count(),
                        expected_mints,
                        "{permission:?} {status} {suffix}"
                    );
                }
            }
        }
    }

    /// A compare GitHub answers `404` with the App's token cannot tell: never `Some(false)`, so a caller does not act
    /// on a commit GitHub has not indexed yet.
    #[laravel::test(app = crate::app::testing)]
    async fn a_compare_answered_404_cannot_tell() {
        let github = crate::github::token::cache_tests::FakeGitHub::start();
        crate::github::token::cache_tests::store_app(crate::github::tests::TEST_KEY).await;
        let mut app_state = AppState::offline().await;
        app_state.github_api = github.api.as_str().into();
        let p = project("github_app", "github.com/a/shop");
        assert_eq!(is_ancestor(&app_state, &p, &sha(1), &sha(2)).await, None);
        // The compare was read with a token, so the `404` is GitHub's answer to it.
        assert_eq!(github.mints().len(), 1);
    }

    /// A transient token-mint outage fails `head` and `commits` directly instead of falling back to unauthenticated
    /// GitHub API requests that burn the 60/hr unauthenticated IP quota.
    #[laravel::test(app = crate::app::testing)]
    async fn token_mint_failure_does_not_fall_back_to_unauthenticated_source_reads() {
        use crate::github::read_cache;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};

        store_app(TEST_KEY).await;
        let state = app_state().await;
        read_cache::resolve().await.unwrap().clear();
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", client::response().status(503))
            .prevent_stray_requests();
        let p = project("github_app", "github.com/a/shop");

        let err = head(&state, &p, "main").await.unwrap_err();
        assert_eq!(err.code(), "source.head_unavailable");
        let err = commits(&state, &p, "main", &sha(1)).await.unwrap_err();
        assert_eq!(err.code(), "instance.auto_deploy_gate_unavailable");
        assert!(
            http.sent()
                .iter()
                .all(|r| r.url().ends_with("/installation") || r.url().ends_with("/access_tokens")),
            "source reads must not run unauthenticated after token-mint failure: {:?}",
            http.sent().iter().map(|r| r.url()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_missing_check_waits_and_a_foreign_or_failed_one_fails() {
        assert_eq!(Gate::from(RequiredCheckState::Passed), Gate::Passed);
        assert_eq!(Gate::from(RequiredCheckState::Missing), Gate::Pending);
        assert_eq!(Gate::from(RequiredCheckState::Pending), Gate::Pending);
        assert_eq!(Gate::from(RequiredCheckState::Failed), Gate::Failed);
    }
}
