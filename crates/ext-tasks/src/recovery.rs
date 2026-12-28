//! The commits a cancelled task never published, kept on the Hub (`task/cancel`, `task/recovery-bundle`).
//!
//! A task's agents cannot push, and Orbit pushes only reviewed work. So when all that a cancel would lose is commits on the
//! task branch, the Hub exports them as a Git bundle, proves that the bundle restores onto the repository's default
//! branch, and stores it before anything of the task is closed or removed. It never pushes them: a push to the task's
//! branch would start CI, or a merge, on work that nobody reviewed and that is being cancelled.
//!
//! A bundle is stored once per commit and never changes. It stays with the task, also after `task:archive`: it is the
//! only copy of that work.

use axum::{
    Json,
    http::{HeaderMap, header},
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use orbit_extension::{Caller, Host, HostResult, OperationOutput, Refusal};
use orbit_proto::instance_check::Commit;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::{
    store::{sql, ts},
    tasks,
};

/// One kept bundle, without its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Bundle {
    pub task_id: i64,
    /// The repository to clone.
    pub repository: String,
    /// The task branch, the one branch the bundle names.
    pub branch: String,
    /// The commit the branch restores to.
    pub head_commit: String,
    /// The default branch the bundle restores onto, and the commit of it the task started from.
    pub base_branch: String,
    pub base_commit: String,
    pub sha256: String,
    pub size_bytes: i64,
    pub created_at: String,
    /// Where to download it from this Hub.
    pub download: String,
    /// How to get the work back.
    pub restore: String,
}

fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The code of a stored bundle that is no longer what Orbit verified.
pub(crate) const DAMAGED: &str = "tasks.recovery_damaged";

fn damaged() -> Refusal {
    Refusal::new(
        500,
        DAMAGED,
        "The stored recovery bundle is not the one Orbit verified.",
    )
}

/// The bundles kept for `task`, newest first.
pub(crate) async fn list(task: i64) -> HostResult<Vec<Bundle>> {
    use crate::database_error as db;
    sql(
        "SELECT repository, branch, head_commit, base_branch, base_commit, sha256, size_bytes, created_at
         FROM task_recovery_bundles WHERE task_id = ?1 ORDER BY id DESC",
    )?
    .bind(task)
    .select()
    .await
    .map_err(db)?
    .iter()
    .map(|row| {
        let text = |at: usize| row.try_get::<String>(at).map_err(db);
        let (repository, branch, head_commit) = (text(0)?, text(1)?, text(2)?);
        let download = format!("/api/v1/tasks/{task}/recovery-bundle?commit={head_commit}");
        let restore = format!(
            "Download the bundle as task-{task}.bundle. In a clone of {repository}, run: git fetch origin && git fetch ./task-{task}.bundle {branch}:recovered/{branch} && git switch recovered/{branch}"
        );
        Ok(Bundle {
            task_id: task,
            repository,
            branch,
            head_commit,
            base_branch: text(3)?,
            base_commit: text(4)?,
            sha256: text(5)?,
            size_bytes: row.try_get(6).map_err(db)?,
            created_at: text(7)?,
            download,
            restore,
        })
    })
    .collect()
}

/// The bytes kept for `task` at `commit`, checked against the digest of what Orbit verified; `None` when none are.
async fn bytes(task: i64, commit: &str) -> HostResult<Option<Vec<u8>>> {
    let Some(row) = sql(
        "SELECT bundle, sha256 FROM task_recovery_bundles WHERE task_id = ?1 AND head_commit = ?2",
    )?
    .bind(task)
    .bind(commit)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    let bundle: Vec<u8> = row.try_get(0).map_err(crate::database_error)?;
    let sha256: String = row.try_get(1).map_err(crate::database_error)?;
    if hex(&bundle) != sha256 {
        return Err(damaged());
    }
    Ok(Some(bundle))
}

/// Whether `task`'s branch at `commit` is kept and still what Orbit verified.
pub(crate) async fn kept(task: i64, commit: &Commit) -> HostResult<bool> {
    Ok(bytes(task, commit.as_str()).await?.is_some())
}

/// Keeps `task`'s branch at `commit`, which its awake `instance` has checked out: exported, proved to restore, stored and
/// read back. A failure at any step keeps nothing and is the caller's to report.
pub(crate) async fn preserve(
    host: &dyn Host,
    task: i64,
    instance: i64,
    commit: &Commit,
) -> HostResult<()> {
    let exported = host.preserve_task_branch(instance, commit.clone()).await?;
    let size = i64::try_from(exported.bundle.len()).unwrap_or(i64::MAX);
    let sha256 = hex(&exported.bundle);
    sql(
        "INSERT INTO task_recovery_bundles
             (task_id, repository, branch, head_commit, base_branch, base_commit, sha256, size_bytes, bundle, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (task_id, head_commit) DO NOTHING",
    )?
    .bind(task)
    .bind(exported.repository)
    .bind(exported.branch)
    .bind(commit.as_str().to_owned())
    .bind(exported.base_branch)
    .bind(exported.base.as_str().to_owned())
    .bind(sha256)
    .bind(size)
    .bind(exported.bundle)
    .bind(ts(Utc::now()))
    .statement()
    .await
    .map_err(crate::database_error)?;
    if !kept(task, commit).await? {
        return Err(damaged());
    }
    tracing::info!(
        task,
        size,
        "Kept the unpublished commits of a cancelled task"
    );
    Ok(())
}

/// The result of an end's Operation: what was kept, and the warning of a forced one. Nothing to say is the empty result.
pub(crate) async fn output(task: i64, forced: Option<&str>) -> HostResult<OperationOutput> {
    let kept = list(task).await?;
    if kept.is_empty() && forced.is_none() {
        return Ok(OperationOutput::default());
    }
    let mut result = Map::from_iter([("task_id".to_owned(), json!(task))]);
    if let Some(warning) = forced {
        result.insert("force".to_owned(), json!(true));
        result.insert("warning".to_owned(), json!(warning));
    }
    if !kept.is_empty() {
        result.insert("recovery_bundles".to_owned(), json!(kept));
    }
    OperationOutput::new(result)
}

/// `task:recovery-bundle`: the task's kept bundles as JSON for a client that accepts it, as an MCP tool does, else the
/// bytes of the newest one, or of the one at `commit`. The work is source code: the caller needs Hub access.
pub(crate) async fn download(
    host: &dyn Host,
    caller: &Caller,
    task: i64,
    query: &Map<String, Value>,
    headers: &HeaderMap,
) -> HostResult<Response> {
    if !host.hub_access(caller).await? {
        return Err(Refusal::new(
            403,
            "node_access.required",
            "Reading a task's recovery bundle needs Hub access.",
        ));
    }
    let mut commit = None;
    for (name, value) in query {
        commit = Some(
            value
                .as_str()
                .filter(|_| name == "commit")
                .and_then(Commit::parse)
                .ok_or_else(|| {
                    crate::validation("commit: the only argument, a full lowercase commit ID")
                })?,
        );
    }
    tasks::find(task).await?;
    let mut kept = list(task).await?;
    if let Some(commit) = &commit {
        kept.retain(|bundle| bundle.head_commit == commit.as_str());
    }
    let json = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if json && commit.is_none() {
        return Ok(([(header::VARY, "Accept")], Json(json!({ "data": kept }))).into_response());
    }
    let Some(bundle) = kept.into_iter().next() else {
        return Err(Refusal::new(
            404,
            "not_found",
            "Orbit kept no such recovery bundle for the task.",
        ));
    };
    if json {
        return Ok((
            [(header::VARY, "Accept")],
            Json(json!({ "data": [bundle] })),
        )
            .into_response());
    }
    let bytes = bytes(task, &bundle.head_commit)
        .await?
        .ok_or_else(damaged)?;
    Ok((
        [
            (header::VARY, "Accept".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"task-{task}.bundle\""),
            ),
        ],
        bytes,
    )
        .into_response())
}
