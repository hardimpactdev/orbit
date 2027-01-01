//! The commit that each Project's default branch is at, as GitHub told the Hub last.
//!
//! A signed `push` webhook tells it at once. The pull request observer, which reads each repository of the App anyway, tells it
//! again when a webhook was missed. So a reader learns it without a request of its own.

use chrono::DateTime;
use serde_json::Value;

use super::{Result, sql};

/// Where a branch of `repository` (`owner/name`) is since `pushed_at`, GitHub's time of the last push in seconds.
pub struct Head<'a> {
    pub repository: &'a str,
    pub branch: &'a str,
    pub commit: &'a str,
    pub pushed_at: i64,
    /// The default branch at GitHub, for a Project that names none.
    pub default_branch: &'a str,
}

/// GitHub's time in seconds. A `push` webhook has a number, and everything else a date.
fn seconds(time: &Value) -> Option<i64> {
    let date = || {
        Some(
            DateTime::parse_from_rfc3339(time.as_str()?)
                .ok()?
                .timestamp(),
        )
    };
    time.as_i64().or_else(date)
}

impl<'a> Head<'a> {
    /// What `body` tells, a `push` webhook whose signature was checked. `None` for a tag and a branch that is gone.
    fn pushed(body: &'a Value) -> Option<Self> {
        let repository = &body["repository"];
        Self::read(
            repository["full_name"].as_str()?,
            body["ref"].as_str()?.strip_prefix("refs/heads/")?,
            body["after"].as_str()?,
            &repository["pushed_at"],
            repository["default_branch"].as_str()?,
        )
    }

    /// What the GraphQL node `repository` tells of its default branch. `None` when GitHub withheld it.
    pub fn listed(repository: &'a Value) -> Option<Self> {
        let branch = &repository["defaultBranchRef"];
        let name = branch["name"].as_str()?;
        Self::read(
            repository["nameWithOwner"].as_str()?,
            name,
            branch["target"]["oid"].as_str()?,
            &repository["pushedAt"],
            name,
        )
    }

    fn read(
        repository: &'a str,
        branch: &'a str,
        commit: &'a str,
        pushed_at: &Value,
        default_branch: &'a str,
    ) -> Option<Self> {
        (commit.bytes().any(|byte| byte != b'0')).then_some(())?;
        Some(Self {
            repository,
            branch,
            commit,
            pushed_at: seconds(pushed_at)?,
            default_branch,
        })
    }

    /// Records it if it is the default branch of a Project of the App. Deliveries and answers can come late and out of order, so
    /// GitHub's own time decides. The order of the commits does not: a branch can go back.
    pub async fn learn(&self) -> Result<()> {
        sql(
            "INSERT INTO github_branch_heads (repository, branch, commit_sha, pushed_at)
             SELECT ?1, ?2, ?3, ?4 FROM projects
             WHERE source_access = 'github_app' AND repository_identity = 'github.com/' || ?1 COLLATE NOCASE
               AND coalesce(default_branch, ?5) = ?2
             LIMIT 1
             ON CONFLICT (repository, branch) DO UPDATE SET
                commit_sha = excluded.commit_sha,
                pushed_at = excluded.pushed_at
             WHERE excluded.pushed_at >= github_branch_heads.pushed_at",
        )?
        .bind(self.repository)
        .bind(self.branch)
        .bind(self.commit)
        .bind(self.pushed_at)
        .bind(self.default_branch)
        .statement()
        .await?;
        Ok(())
    }
}

/// Learns from `body`, a `push` webhook whose signature was checked.
pub async fn learn_push(body: &[u8]) -> Result<()> {
    let body = serde_json::from_slice(body).unwrap_or(Value::Null);
    match Head::pushed(&body) {
        Some(head) => head.learn().await,
        None => Ok(()),
    }
}

/// The commit that `branch` of the repository `owner/name` is at. `None` while GitHub did not tell.
pub async fn known(repository: &str, branch: &str) -> Result<Option<String>> {
    sql("SELECT commit_sha FROM github_branch_heads WHERE repository = ?1 AND branch = ?2")?
        .bind(repository)
        .bind(branch)
        .scalar()
        .await
}
