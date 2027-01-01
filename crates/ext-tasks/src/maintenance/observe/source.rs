//! What is known of the source behind a Project's observation (`task_project_sources`): when it was last read, what that confirmed, and
//! which commits its branch left behind.

use orbit_extension::{HostResult, ProjectFacts};
use orbit_proto::instance_check::Commit;

use super::{ProjectSource, database_error, decode, encode, sql};

/// How many of the commits that a branch left last are kept for a Project.
const KEPT: usize = 50;
/// For how many seconds after a push GitHub can still answer with the commit before.
const SETTLES: i64 = 600;

/// What a signed webhook tells of a push to a Project's repository.
pub(crate) struct Push<'a> {
    pub(crate) branch: &'a str,
    /// The default branch of the repository at GitHub.
    pub(crate) default_branch: Option<&'a str>,
    pub(crate) before: Option<&'a Commit>,
    pub(crate) head: &'a Commit,
    /// GitHub's time of the push, in seconds. Deliveries can come late and out of order.
    pub(crate) pushed_at: Option<i64>,
}

/// Where a branch is, as far as anything told.
#[derive(Clone, Default)]
pub(super) struct Branch {
    name: Option<String>,
    head: Option<String>,
    pushed_at: Option<i64>,
    /// The commits that it left last, the newest at the end.
    left: Vec<String>,
}

impl Branch {
    async fn of(project: i64) -> HostResult<Self> {
        let row = sql(
            "SELECT branch, pushed_commit, pushed_at, superseded FROM task_project_sources WHERE project_id = ?1",
        )?
        .bind(project)
        .select_one()
        .await
        .map_err(database_error)?;
        let Some(row) = row else {
            return Ok(Self::default());
        };
        Ok(Self {
            name: row.try_get(0).map_err(database_error)?,
            head: row.try_get(1).map_err(database_error)?,
            pushed_at: row.try_get(2).map_err(database_error)?,
            left: decode(&row.try_get::<String>(3).map_err(database_error)?)?,
        })
    }

    /// What is known of the branch `name`, which is nothing when this is another one.
    fn named(self, name: &str) -> Self {
        if self.name.as_deref() == Some(name) {
            return self;
        }
        Self {
            name: Some(name.to_owned()),
            ..Self::default()
        }
    }

    /// Whether `commit` can be where the branch is, or later. A full list has forgotten some, so then only the head can.
    fn allows(&self, commit: &str) -> bool {
        match self.head.as_deref() {
            Some(head) if head != commit => {
                self.left.len() < KEPT && !self.left.iter().any(|left| left == commit)
            }
            _ => true,
        }
    }

    /// Whether the last push is so recent that GitHub may not tell of it yet.
    fn settles(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        self.pushed_at
            .is_some_and(|pushed_at| now - pushed_at < SETTLES)
    }

    fn leave(&mut self, commits: impl IntoIterator<Item = String>) {
        for commit in commits {
            self.left.retain(|left| *left != commit);
            self.left.push(commit);
        }
        self.left.retain(|left| Some(left) != self.head.as_ref());
        self.left.drain(..self.left.len().saturating_sub(KEPT));
    }

    fn go_to(&mut self, head: &str) {
        let before = self.head.replace(head.to_owned());
        self.leave(before);
    }

    async fn save(&self, project: i64) -> HostResult<()> {
        sql(
            "INSERT INTO task_project_sources (project_id, branch, pushed_commit, pushed_at, superseded) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (project_id) DO UPDATE SET
                branch = excluded.branch,
                pushed_commit = excluded.pushed_commit,
                pushed_at = excluded.pushed_at,
                superseded = excluded.superseded",
        )?
        .bind(project)
        .bind(&self.name)
        .bind(&self.head)
        .bind(self.pushed_at)
        .bind(encode(&self.left)?)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    }
}

/// The repository that an observation of `project` is recorded for: `owner/name` for one of the GitHub App, and host and path for
/// any other. `None` for a Project without a repository, which has nothing to observe.
pub(super) async fn repository(project: &ProjectFacts) -> HostResult<Option<String>> {
    if project.github_repository.is_some() {
        return Ok(project.github_repository.clone());
    }
    let identity = sql("SELECT repository_identity FROM projects WHERE id = ?1")?
        .bind(project.id)
        .scalar::<Option<String>>()
        .await
        .map_err(database_error)?;
    Ok(identity.flatten())
}

/// Every Project that has a repository.
pub(super) async fn projects() -> HostResult<Vec<i64>> {
    sql("SELECT id FROM projects WHERE repository_identity IS NOT NULL ORDER BY id")?
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect()
}

/// The source that `project` is configured for.
pub(super) fn configured(project: &ProjectFacts, repository: &str) -> String {
    let branch = project.default_branch.as_deref().unwrap_or_default();
    format!("{repository} {branch}")
}

/// Whether no read of the `source` of `project` ended in the last `hours`.
pub(super) async fn is_due(project: i64, source: &str, hours: i64) -> HostResult<bool> {
    let recent = sql(
        "SELECT count(*) FROM task_project_sources
         WHERE project_id = ?1 AND attempted_source = ?2 AND julianday(attempted_at) > julianday('now') - ?3 / 24.0",
    )?
    .bind(project)
    .bind(source)
    .bind(hours)
    .scalar::<i64>()
    .await
    .map_err(database_error)?;
    Ok(recent == Some(0))
}

/// A read of a source, from before anybody is asked.
#[derive(Clone)]
pub(super) struct Read {
    /// Which source it is ([`configured`]).
    source: String,
    /// The commit that the last read found at the public repository, and recorded the inventory of.
    pub(super) public_commit: Option<String>,
    branch: Branch,
}

impl Read {
    /// Nothing confirms what is recorded from here on, so that a read that is cut off confirms nothing either.
    pub(super) async fn begin(project: i64, source: &str) -> HostResult<Self> {
        let public_commit =
            sql("SELECT public_commit FROM task_project_sources WHERE project_id = ?1")?
                .bind(project)
                .scalar::<Option<String>>()
                .await
                .map_err(database_error)?
                .flatten();
        let branch = Branch::of(project).await?;
        sql("INSERT INTO task_project_sources (project_id) VALUES (?1)
             ON CONFLICT (project_id) DO UPDATE SET attempted_at = NULL, public_commit = NULL")?
        .bind(project)
        .statement()
        .await
        .map_err(database_error)?;
        lose(project).await?;
        Ok(Self {
            source: source.to_owned(),
            public_commit,
            branch,
        })
    }

    /// Records that the read ended. When the next one is due does not depend on the answer: what a lockfile has must not show in when
    /// anybody is asked.
    pub(super) async fn end(&self, project: i64) -> HostResult<()> {
        sql(
            "UPDATE task_project_sources
             SET attempted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), attempted_source = ?2 WHERE project_id = ?1",
        )?
        .bind(project)
        .bind(&self.source)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(())
    }

    /// Ends the read with what it `found`. Answers whether the inventory of that is to be recorded.
    ///
    /// A checkout stays where it is when the branch goes on, so a commit that the branch left does not count there. The public
    /// repository tells where the branch is. It is believed against what a push told, once that had the time to get through. When a
    /// push came in during the read, only the commit that it went to counts.
    pub(super) async fn found(&self, project: i64, found: &ProjectSource) -> HostResult<bool> {
        let (name, commit, public) = (&*found.branch, &*found.commit, found.public);
        let mut branch = Branch::of(project).await?.named(name);
        let asked = self.branch.clone().named(name);
        let counts = if (asked.head, asked.pushed_at) == (branch.head.clone(), branch.pushed_at) {
            branch.allows(commit) || (public && !branch.settles())
        } else {
            branch.head.as_deref() == Some(commit)
        };
        if public && counts {
            branch.go_to(commit);
            branch.save(project).await?;
        }
        // GitHub did not get that far yet, so the next tick asks again.
        if counts || !public {
            self.end(project).await?;
        }
        // What is recorded of a later commit is worth more than one that the branch left.
        if !counts && has_other(project, name, commit).await? {
            return Ok(false);
        }
        sql(
            "UPDATE task_project_sources SET read_commit = ?2, public_commit = ?3 WHERE project_id = ?1",
        )?
        .bind(project)
        .bind(counts.then_some(commit))
        .bind(public.then_some(commit))
        .statement()
        .await
        .map_err(database_error)?;
        Ok(true)
    }
}

/// The commit that the last read confirmed.
pub(super) async fn read_commit(project: i64) -> HostResult<Option<String>> {
    let commit = sql("SELECT read_commit FROM task_project_sources WHERE project_id = ?1")?
        .bind(project)
        .scalar::<Option<String>>()
        .await
        .map_err(database_error)?;
    Ok(commit.flatten())
}

/// The recorded findings stay to be seen, but nothing confirms them any more until the source is read again.
async fn lose(project: i64) -> HostResult<()> {
    for statement in [
        "UPDATE task_project_sources SET read_commit = NULL WHERE project_id = ?1",
        "UPDATE task_project_observations SET evidence = NULL WHERE project_id = ?1",
    ] {
        sql(statement)?
            .bind(project)
            .statement()
            .await
            .map_err(database_error)?;
    }
    Ok(())
}

/// Whether the observation of `project` is of another commit of `branch` than `commit`.
async fn has_other(project: i64, branch: &str, commit: &str) -> HostResult<bool> {
    let found = sql(
        "SELECT count(*) FROM task_project_observations WHERE project_id = ?1 AND branch = ?2 AND commit_sha <> ?3",
    )?
    .bind(project)
    .bind(branch)
    .bind(commit)
    .scalar::<i64>()
    .await
    .map_err(database_error)?;
    Ok(found != Some(0))
}

/// Records where `push` moved the branch, in the caller's transaction. Answers whether the source has to be read for it.
pub(super) async fn push(project: i64, push: &Push<'_>) -> HostResult<bool> {
    let mut branch = Branch::of(project).await?.named(push.branch);
    let observed = sql(
        "SELECT commit_sha FROM task_project_observations WHERE project_id = ?1 AND branch = ?2",
    )?
    .bind(project)
    .bind(push.branch)
    .scalar::<String>()
    .await
    .map_err(database_error)?;
    let text = |commit: &Commit| commit.as_str().to_owned();
    branch.leave(push.before.map(text));
    // A late delivery tells of commits that the branch has left since. A branch can also go back: its last push counts, and not the
    // order of the commits.
    let late = push
        .pushed_at
        .zip(branch.pushed_at)
        .is_some_and(|(of, last)| of < last);
    let moved = !late && branch.head.as_deref() != Some(push.head.as_str());
    if late {
        branch.leave([text(push.head)]);
    } else {
        branch.leave(observed.clone());
        branch.go_to(push.head.as_str());
        branch.pushed_at = push.pushed_at.or(branch.pushed_at);
    }
    branch.save(project).await?;
    if observed.is_some_and(|commit| !branch.allows(&commit)) {
        lose(project).await?;
    }
    // A delivery that comes late or twice moves nothing.
    Ok(moved)
}
