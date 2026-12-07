//! Deployment source evidence, read by the Gateway (Orbit's `RemoteBranchHeads` and `ReadDeploymentSourceAction`):
//!
//! - [`head`]: a branch's head by `git ls-remote`, for any origin.
//! - [`commits`]: up to 20 first-parent commits from the head back to a base, each with whether it descends from the
//!   base, from GitHub's API.
//! - [`checks`]: the newest check runs of one name on one commit, from GitHub's API.
//!
//! The GitHub reads need a GitHub-hosted repository read through the GitHub App (`source_access` `github_app`). The
//! App's installation token is the GitHub App family's to mint; until it is configured, reads go out without one,
//! which public repositories answer. No token ever reaches an argument, a log or an error.

use std::time::Duration;

use laravel::http::client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::projects::Project;

/// GitHub's REST API.
const API: &str = "https://api.github.com";
/// The most commits a candidate list holds, and the most a read scans (Orbit's `CandidateLimit` and page size).
pub const CANDIDATES: usize = 20;
const SCAN: usize = 100;
const LS_REMOTE_SECONDS: u64 = 30;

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

/// The head of `branch` at `url`, a full commit id.
pub async fn head(url: &str, branch: &str) -> Result<String, SourceError> {
    let unavailable = SourceError::HeadUnavailable;
    let reference = format!("refs/heads/{branch}");
    let run = tokio::process::Command::new("git")
        .args(["ls-remote", "--heads", "--", url, &reference])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false")
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(LS_REMOTE_SECONDS), run)
        .await
        .map_err(|_| {
            unavailable(format!(
                "git ls-remote took longer than {LS_REMOTE_SECONDS}s"
            ))
        })?
        .map_err(|e| unavailable(format!("git ls-remote: {e}")))?;
    if !out.status.success() {
        return Err(unavailable(format!(
            "git ls-remote exited with {}",
            out.status.code().unwrap_or(-1)
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|l| l.split_once('\t'))
        .find(|(_, r)| *r == reference)
        .map(|(sha, _)| sha.to_owned())
        .filter(|sha| is_commit(sha))
        .ok_or_else(|| unavailable(format!("the origin has no branch {branch}")))
}

/// `owner/repository` of a Project read through the GitHub App from github.com.
fn repository(p: &Project) -> Result<String, SourceError> {
    let identity = p.repository_identity.as_deref().unwrap_or_default();
    match identity.strip_prefix("github.com/") {
        Some(path) if p.source_access == "github_app" && path.split('/').count() == 2 => {
            Ok(path.to_owned())
        }
        _ => Err(SourceError::GateUnreadable),
    }
}

/// The GitHub App installation token for the Project's repository, once the GitHub App is configured. None reads
/// without one.
async fn token(_p: &Project) -> Result<Option<String>, SourceError> {
    Ok(None)
}

async fn get(p: &Project, path: &str) -> Result<Value, SourceError> {
    let mut req = client::get(format!("{API}{path}"))
        .accept("application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .user_agent("orbit-gateway");
    if let Some(t) = token(p).await? {
        req = req.token(t);
    }
    let res = req
        .await
        .map_err(|e| SourceError::GateUnavailable(format!("GitHub: {}", redact_error(&e))))?;
    if !res.successful() {
        return Err(SourceError::GateUnavailable(format!(
            "GitHub answered {}",
            res.status().as_u16()
        )));
    }
    res.json()
        .map_err(|_| SourceError::GateUnavailable("GitHub answered no JSON".into()))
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
pub async fn commits(p: &Project, branch: &str, base: &str) -> Result<Commits, SourceError> {
    let repo = repository(p)?;
    let rows: Vec<Row> = serde_json::from_value(
        get(
            p,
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
        let compare = get(p, &format!("/repos/{repo}/compare/{base}...{}", row.sha)).await?;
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

/// One check run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub head_sha: String,
    pub app: Option<String>,
    pub status: String,
    pub conclusion: Option<String>,
}

/// The check runs named `gate` on `commit`, newest first.
pub async fn checks(p: &Project, commit: &str, gate: &str) -> Result<Vec<Check>, SourceError> {
    let repo = repository(p)?;
    let body = get(
        p,
        &format!("/repos/{repo}/commits/{commit}/check-runs?check_name={gate}&filter=latest"),
    )
    .await?;
    let runs = body["check_runs"]
        .as_array()
        .ok_or_else(|| SourceError::GateUnavailable("GitHub answered no check runs".into()))?;
    Ok(runs
        .iter()
        .map(|r| Check {
            name: r["name"].as_str().unwrap_or_default().to_owned(),
            head_sha: r["head_sha"].as_str().unwrap_or_default().to_owned(),
            app: r["app"]["slug"].as_str().map(str::to_owned),
            status: r["status"].as_str().unwrap_or_default().to_owned(),
            conclusion: r["conclusion"].as_str().map(str::to_owned),
        })
        .filter(|c| c.name == gate && c.head_sha == commit)
        .collect())
}

/// What a commit's gate says: passed, still running, or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Passed,
    Pending,
    Failed,
}

/// Orbit's reading of a gate's check runs: the newest run decides; none yet is pending.
pub fn gate(checks: &[Check]) -> Gate {
    match checks.first() {
        None => Gate::Pending,
        Some(c) if c.status != "completed" => Gate::Pending,
        Some(c) if c.conclusion.as_deref() == Some("success") => Gate::Passed,
        Some(_) => Gate::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    #[laravel::test(app = crate::app::testing)]
    async fn a_branch_head_comes_from_ls_remote() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let sha = git(&["rev-parse", "HEAD"]);
        let url = dir.path().to_str().unwrap();
        assert_eq!(head(url, "main").await.unwrap(), sha);
        let err = head(url, "release").await.unwrap_err();
        assert_eq!(err.code(), "source.head_unavailable");
    }

    #[test]
    fn only_github_app_projects_on_github_read_checks() {
        assert_eq!(
            repository(&project("github_app", "github.com/a/shop")).unwrap(),
            "a/shop"
        );
        for (access, identity) in [
            ("gh_cli", "github.com/a/shop"),
            ("github_app", "gitlab.com/a/shop"),
        ] {
            assert_eq!(
                repository(&project(access, identity)),
                Err(SourceError::GateUnreadable)
            );
        }
    }

    fn sha(n: u8) -> String {
        format!("{n:0>40}")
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
            .with("api.github.com/repos/a/shop/commits?*", rows)
            .with(
                "api.github.com/repos/a/shop/compare/*",
                json!({"status": "ahead"}),
            );
        let c = commits(&p, "main", &sha(1)).await.unwrap();
        assert_eq!(c.head, sha(3));
        let walked: Vec<&str> = c.commits.iter().map(|c| c.sha.as_str()).collect();
        assert_eq!(walked, [sha(3), sha(2)]);
        assert!(c.reached_base && !c.truncated && c.commits[0].descends);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn checks_read_the_gate_and_its_state() {
        let p = project("github_app", "github.com/a/shop");
        let runs = json!({"check_runs": [
            {"name": "ci", "head_sha": sha(3), "app": {"slug": "github-actions"}, "status": "completed", "conclusion": "success"},
            {"name": "lint", "head_sha": sha(3), "app": null, "status": "completed", "conclusion": "failure"},
        ]});
        let _http = client::fake().with("api.github.com/repos/a/shop/commits/*/check-runs*", runs);
        let found = checks(&p, &sha(3), "ci").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(gate(&found), Gate::Passed);
        assert_eq!(gate(&[]), Gate::Pending);
        let mut running = found[0].clone();
        running.status = "in_progress".into();
        assert_eq!(gate(&[running.clone()]), Gate::Pending);
        running.status = "completed".into();
        running.conclusion = Some("failure".into());
        assert_eq!(gate(&[running]), Gate::Failed);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_github_error_is_unavailable() {
        let p = project("github_app", "github.com/a/shop");
        let _http = client::fake().with("api.github.com/*", client::response().status(502));
        let err = checks(&p, &sha(3), "ci").await.unwrap_err();
        assert_eq!(err.code(), "instance.auto_deploy_gate_unavailable");
    }
}
