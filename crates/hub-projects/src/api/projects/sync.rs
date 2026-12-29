//! `GET /api/v1/project-sync` (`project:sync`): one authoritative snapshot of the Projects, icons and General-thread
//! filings a caller sees, so a Conn client reconciles them in one request instead of one call per thread.
//!
//! The snapshot is read in one SQLite transaction with set-based queries, so every filing names a Project in the same
//! snapshot, and a thread in a listed environment without a filing is unfiled. The authenticated [`Caller`] decides
//! what it holds, whether `identify_caller` resolved it from a WireGuard peer or the in-process MCP dispatcher supplied
//! it; nothing the request carries counts as access:
//!
//! - environments: an Instance's or a host Node's Conn Server whose serving node is the caller or a node it holds a
//!   direct grant to, as [`access::thread_filing_access`] decides one. Hub authority alone does not reach them.
//! - Projects: those [`access::allows_project`] admits, and every Project filed in a reached environment (its filings
//!   already disclose its `{ id, slug }`).
//! - filings: every filing in a reached environment.
//!
//! More than [`MAX_PROJECTS`] Projects or [`MAX_FILINGS`] filings refuses the whole snapshot with
//! `422 project_sync.too_large`; it is never truncated.

use axum::{Extension, http::StatusCode};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use laravel::db::Row;
use serde::Serialize;
use serde_json::json;

use crate::{
    AppState,
    access::{self, Caller},
    api::{ApiError, ApiResult, data},
    db::{self, projects::ProjectIcon},
};

/// The most Projects one snapshot carries.
pub const MAX_PROJECTS: usize = 5_000;
/// The most filings one snapshot carries.
pub const MAX_FILINGS: usize = 50_000;

/// A Project in the snapshot: its identity and shared icon with the revision an icon write names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub icon: Option<ProjectIcon>,
    pub icon_revision: i64,
}

/// A General-thread filing in the snapshot. `updated_at` moves on with every file or move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncFiling {
    pub environment_id: String,
    pub thread_id: String,
    pub project_id: i64,
    pub updated_at: DateTime<Utc>,
}

/// The caps the snapshot was read under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SyncLimits {
    pub projects: usize,
    pub filings: usize,
}

/// One consistent snapshot. `environments` lists every environment whose filings it holds in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub environments: Vec<String>,
    pub projects: Vec<SyncProject>,
    pub filings: Vec<SyncFiling>,
    pub limits: SyncLimits,
}

/// Prefixes a query with the caller's reach (`?1` is the caller's node): `reach`, the nodes it is or holds a direct
/// grant to, and `envs`, the environments those nodes serve. An environment registered by an Instance is served by
/// that Instance's node even when a host Node lists the same id, as [`db::conn::serving_node`] resolves it.
macro_rules! with_reach {
    ($query:literal) => {
        concat!(
            "WITH reach(node) AS (
                SELECT id FROM nodes WHERE name = ?1 UNION SELECT serving FROM node_access WHERE consumer = (SELECT id FROM nodes WHERE name = ?1)
            ),
            envs(environment_id) AS (
                SELECT environment_id FROM conn_environments
                WHERE environment_id IS NOT NULL AND node IN (SELECT node FROM reach)
                UNION
                SELECT n.environment_id FROM conn_node_environments n
                WHERE n.node IN (SELECT node FROM reach)
                  AND NOT EXISTS (SELECT 1 FROM conn_environments e WHERE e.environment_id = n.environment_id)
            ) ",
            $query
        )
    };
}

pub(super) async fn sync(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
) -> ApiResult {
    let snapshot = crate::api::transaction(async || read(&state, &caller.node).await).await?;
    Ok(data(json!(snapshot)))
}

fn too_large(kind: &str, limit: usize) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "project_sync.too_large",
        format!("The snapshot holds more than {limit} {kind}; it is refused, never truncated."),
    )
    .with_details(json!({"kind": kind, "limit": limit}))
}

fn project(r: &Row) -> db::Result<SyncProject> {
    Ok(SyncProject {
        id: r.try_get(0)?,
        slug: r.try_get(1)?,
        name: r.try_get(2)?,
        icon: r
            .try_get::<Option<String>>(3)?
            .map(|icon| {
                serde_json::from_str(&icon)
                    .map_err(|e| laravel::Error::msg(format!("stored project icon: {e}")))
            })
            .transpose()?,
        icon_revision: r.try_get(4)?,
    })
}

fn filing(r: &Row) -> db::Result<SyncFiling> {
    Ok(SyncFiling {
        environment_id: r.try_get(0)?,
        thread_id: r.try_get(1)?,
        project_id: r.try_get(2)?,
        updated_at: db::time(r, 3)?,
    })
}

/// Reads the snapshot `consumer` sees. Runs inside the caller's transaction.
async fn read(state: &AppState, consumer: &str) -> ApiResult<Snapshot> {
    let authority = access::has_hub_authority(state, consumer).await?;
    let environments = db::sql(with_reach!("SELECT environment_id FROM envs ORDER BY 1"))?
        .bind(consumer)
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect::<db::Result<Vec<String>>>()?;
    let projects = db::sql(with_reach!(
        "SELECT p.id, p.slug, p.name, p.icon, p.icon_revision FROM projects p
         WHERE ?2
            OR p.node IN (SELECT node FROM reach)
            OR EXISTS (SELECT 1 FROM instances i
                       WHERE i.project_id = p.id AND i.node IN (SELECT node FROM reach))
            OR EXISTS (SELECT 1 FROM project_thread_filings f
                       WHERE f.project_id = p.id AND f.environment_id IN (SELECT environment_id FROM envs))
         ORDER BY p.id LIMIT ?3"
    ))?
    .bind(consumer)
    .bind(authority)
    .bind(cap(MAX_PROJECTS))
    .select()
    .await?
    .iter()
    .map(project)
    .collect::<db::Result<Vec<_>>>()?;
    if projects.len() > MAX_PROJECTS {
        return Err(too_large("projects", MAX_PROJECTS));
    }
    let filings = db::sql(with_reach!(
        "SELECT f.environment_id, f.thread_id, f.project_id, f.updated_at
         FROM project_thread_filings f
         WHERE f.environment_id IN (SELECT environment_id FROM envs)
         ORDER BY f.environment_id, f.thread_id LIMIT ?2"
    ))?
    .bind(consumer)
    .bind(cap(MAX_FILINGS))
    .select()
    .await?
    .iter()
    .map(filing)
    .collect::<db::Result<Vec<_>>>()?;
    if filings.len() > MAX_FILINGS {
        return Err(too_large("filings", MAX_FILINGS));
    }
    Ok(Snapshot {
        environments,
        projects,
        filings,
        limits: SyncLimits {
            projects: MAX_PROJECTS,
            filings: MAX_FILINGS,
        },
    })
}

/// One row past `max`, so an oversized snapshot is seen without reading all of it.
fn cap(max: usize) -> i64 {
    i64::try_from(max).map_or(i64::MAX, |max| max.saturating_add(1))
}
