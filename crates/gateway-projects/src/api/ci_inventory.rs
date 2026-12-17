//! `GET /api/v1/ci/inventory` (`ci:inventory`): the fleet's CI runner inventory in one read.
//!
//! - `organizations`: each stored organization installation's self-hosted runners, read with an installation token
//!   that holds only `organization_self_hosted_runners: read`. A suspended installation is listed without a GitHub
//!   call.
//! - `repositories`: each observed Actions source whose `owner/name` the Gateway knows, read with a token for that
//!   one repository ID that holds only `administration: read`.
//! - `scalesets`: the non-cleaned Linux Scale Set proofs and native macOS Scale Sets and assignments in SQLite.
//! - `actions`: the observed Actions sources and their active and recent jobs in SQLite.
//!
//! One organization or repository GitHub refuses carries its own status and never fails the read. Without a GitHub
//! App the read still answers the SQLite parts. No token, JWT, session, order or JIT configuration is in the answer.
//! The read starts no Operation and writes nothing; it is separate from Factory's `ci:runners`.

use std::collections::BTreeMap;

use axum::{
    http::header,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_gateway_core::db::{self, actions as adb, scaleset as sdb, scaleset_macos as mdb};
use orbit_proto::scaleset::{APPROVED_REPOSITORY, APPROVED_REPOSITORY_ID};
use serde_json::{Value, json};

use super::{ApiResult, data};
use crate::AppState;
use crate::github::{
    Credentials, Repository,
    actions::observe::WINDOW,
    inventory::{self, ReadStatus, RunnerRead, Target},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("ci:inventory", "/ci/inventory", show);
}

async fn show(state: Inject<AppState>) -> ApiResult<Response> {
    let generated_at = Utc::now();
    let proofs = sdb::list_uncleaned().await?;
    let sets = mdb::list_uncleaned_sets().await?;
    let assignments = mdb::list_uncleaned_assignments().await?;
    let sources = adb::summaries().await?;
    let jobs = adb::recent_jobs(generated_at - WINDOW).await?;

    let names = repository_names(
        proofs
            .iter()
            .map(|p| (p.repository_id, p.repository.as_str()))
            .chain(
                sets.iter()
                    .map(|s| (s.repository_id, s.repository.as_str())),
            )
            .chain(
                assignments
                    .iter()
                    .map(|a| (a.repository_id, a.repository.as_str())),
            ),
    );

    let app = db::github::app().await?;
    let github_app_configured = app.is_some();
    let mut organizations = Vec::new();
    let mut repositories = Vec::new();
    if let Some(app) = app {
        let installations = app.installations.unwrap_or_default();
        let credentials = Credentials::new(app.identity.app_id, app.private_key.into_inner());
        for installation in installations
            .iter()
            .filter(|i| i.account_type == db::github::OwnerType::Organization)
        {
            let read = if installation.suspended {
                RunnerRead {
                    status: ReadStatus::Suspended,
                    runners: Vec::new(),
                }
            } else {
                inventory::runners(
                    &state.github_api,
                    &credentials,
                    &Target::Organization {
                        installation_id: installation.id,
                        account: installation.account.clone(),
                    },
                )
                .await
            };
            organizations.push(json!({
                "account": installation.account,
                "installation_id": installation.id,
                "status": read.status,
                "error_code": read.status.error_code(),
                "runners": read.runners,
            }));
        }
        for source in &sources {
            let Some(repository) = names.get(&source.repository_id) else {
                continue;
            };
            let read = inventory::runners(
                &state.github_api,
                &credentials,
                &Target::Repository {
                    installation_id: source.installation_id,
                    repository_id: source.repository_id,
                    repository: repository.clone(),
                },
            )
            .await;
            repositories.push(json!({
                "repository": repository,
                "repository_id": source.repository_id,
                "installation_id": source.installation_id,
                "status": read.status,
                "error_code": read.status.error_code(),
                "runners": read.runners,
            }));
        }
    }

    let linux_proofs: Vec<Value> = proofs
        .iter()
        .map(|p| {
            json!({
                "operation_id": p.operation_id,
                "node": p.node,
                "organization": p.organization,
                "repository": p.repository,
                "scale_set_name": p.scale_set_name,
                "runner_name": p.runner_name,
                "job_name": p.job_name,
                "phase": p.phase.as_str(),
                "quarantine_reason": p.quarantine_reason,
                "created_at": p.created_at,
                "updated_at": p.updated_at,
            })
        })
        .collect();
    let macos_sets: Vec<Value> = sets
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "node": s.node,
                "organization": s.organization,
                "repository": s.repository,
                "scale_set_name": s.scale_set_name,
                "scale_set_id": s.scale_set_id,
                "phase": s.phase.as_str(),
                "quarantine_reason": s.quarantine_reason,
                "created_at": s.created_at,
                "updated_at": s.updated_at,
            })
        })
        .collect();
    let macos_assignments: Vec<Value> = assignments
        .iter()
        .map(|a| {
            json!({
                "operation_id": a.operation_id,
                "node": a.node,
                "host_slot": a.host_slot,
                "organization": a.organization,
                "repository": a.repository,
                "scale_set_name": a.scale_set_name,
                "runner_name": a.runner_name,
                "job_name": a.job_name,
                "job_id": a.job_id,
                "phase": a.phase.as_str(),
                "quarantine_reason": a.quarantine_reason,
                "created_at": a.created_at,
                "updated_at": a.updated_at,
            })
        })
        .collect();
    let action_sources: Vec<Value> = sources
        .iter()
        .map(|s| {
            json!({
                "repository_id": s.repository_id,
                "installation_id": s.installation_id,
                "repository": names.get(&s.repository_id),
                "state": s.state.as_str(),
                "last_reconciled_at": s.last_reconciled_at,
                "active_attempts": s.active_attempts,
                "last_refusal_code": s.last_refusal_code,
            })
        })
        .collect();
    let action_jobs: Vec<Value> = jobs
        .iter()
        .map(|j| {
            json!({
                "repository_id": j.repository_id,
                "repository": names.get(&j.repository_id),
                "run_id": j.run_id,
                "run_attempt": j.run_attempt,
                "job_id": j.job_id,
                "workflow": j.workflow,
                "head_sha": j.head_sha,
                "event": j.event,
                "pull_request": j.pull_request,
                "labels": j.labels,
                "status": j.status.as_str(),
                "conclusion": j.conclusion,
                "runner_id": j.runner_id,
                "runner_name": j.runner_name,
                "created_at": j.created_at,
                "started_at": j.started_at,
                "completed_at": j.completed_at,
                "read_at": j.read_at,
            })
        })
        .collect();

    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({
            "generated_at": generated_at,
            "github_app_configured": github_app_configured,
            "organizations": organizations,
            "repositories": repositories,
            "scalesets": {
                "linux_proofs": linux_proofs,
                "macos_sets": macos_sets,
                "macos_assignments": macos_assignments,
            },
            "actions": {
                "window_hours": WINDOW.num_hours(),
                "sources": action_sources,
                "jobs": action_jobs,
            },
        })),
    )
        .into_response())
}

/// The `owner/name` of each repository ID the Gateway knows: the approved Orbit repository, then each Scale Set
/// record's repository. A name that is not a plain `owner/name` is left out.
fn repository_names<'a>(
    recorded: impl IntoIterator<Item = (i64, &'a str)>,
) -> BTreeMap<i64, String> {
    let mut names = BTreeMap::from([(APPROVED_REPOSITORY_ID, APPROVED_REPOSITORY.to_owned())]);
    for (id, repository) in recorded {
        if id > 0 && !repository.starts_with("github.com/") && Repository::parse(repository).is_ok()
        {
            names.entry(id).or_insert_with(|| repository.to_owned());
        }
    }
    names
}

#[cfg(test)]
#[path = "ci_inventory_tests.rs"]
mod tests;
