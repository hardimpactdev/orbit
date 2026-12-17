//! `GET /api/v1/ci/inventory` (`ci:inventory`): the fleet's CI runner inventory in one read.
//!
//! - `organizations`: each stored organization installation's self-hosted runners, read with an installation token
//!   that holds only `organization_self_hosted_runners: read`. A suspended installation is listed without a GitHub
//!   call.
//! - `repositories`: each observed Actions source whose `owner/name` the Gateway knows, read with a token for that
//!   one repository ID that holds only `administration: read`. A repository whose installation is suspended is listed
//!   without a GitHub call or a cached listing.
//! - `scalesets`: the non-cleaned Linux Scale Set proofs and native macOS Scale Sets and assignments in SQLite.
//! - `actions`: the observed Actions sources and their active and recent jobs in SQLite.
//!
//! The GitHub listings run [`inventory::CONCURRENCY`] at a time under one [`GITHUB_DEADLINE`], so a stalled GitHub
//! never costs the stored inventory. One organization or repository GitHub refuses carries its own status and never
//! fails the read. Without a GitHub
//! App the read still answers the SQLite parts. No token, JWT, session, order or JIT configuration is in the answer.
//! The read starts no Operation and writes nothing; it is separate from Factory's `ci:runners`.

use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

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

/// How long the GitHub listings of one read may take together, well inside the route's 30-second limit so the stored
/// inventory is always answered. A listing still unfinished then is reported `unavailable`.
pub const GITHUB_DEADLINE: Duration = Duration::from_secs(12);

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
        let suspended: HashSet<i64> = installations
            .iter()
            .filter(|i| i.suspended)
            .map(|i| i.id)
            .collect();
        // Each listing, with the target to read, or none for a suspended installation GitHub is not asked about.
        let mut listings: Vec<(Value, Option<Target>)> = Vec::new();
        for installation in installations
            .iter()
            .filter(|i| i.account_type == db::github::OwnerType::Organization)
        {
            let target = (!installation.suspended).then(|| Target::Organization {
                installation_id: installation.id,
                account: installation.account.clone(),
            });
            let entry =
                json!({"account": installation.account, "installation_id": installation.id});
            listings.push((entry, target));
        }
        let organization_count = listings.len();
        for source in &sources {
            let Some(repository) = names.get(&source.repository_id) else {
                continue;
            };
            let target =
                (!suspended.contains(&source.installation_id)).then(|| Target::Repository {
                    installation_id: source.installation_id,
                    repository_id: source.repository_id,
                    repository: repository.clone(),
                });
            let entry = json!({
                "repository": repository,
                "repository_id": source.repository_id,
                "installation_id": source.installation_id,
            });
            listings.push((entry, target));
        }

        let credentials = Credentials::new(app.identity.app_id, app.private_key.into_inner());
        let targets: Vec<Target> = listings.iter().filter_map(|(_, t)| t.clone()).collect();
        let deadline = tokio::time::Instant::now() + GITHUB_DEADLINE;
        let mut reads = inventory::runners_all(&state.github_api, &credentials, &targets, deadline)
            .await
            .into_iter();
        for (index, (mut entry, target)) in listings.into_iter().enumerate() {
            let read = match target {
                Some(_) => reads.next().unwrap_or(RunnerRead {
                    status: ReadStatus::Unavailable,
                    runners: Vec::new(),
                }),
                None => RunnerRead {
                    status: ReadStatus::Suspended,
                    runners: Vec::new(),
                },
            };
            entry["status"] = json!(read.status);
            entry["error_code"] = json!(read.status.error_code());
            entry["runners"] = json!(read.runners);
            if index < organization_count {
                organizations.push(entry);
            } else {
                repositories.push(entry);
            }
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
                "quarantine_reason": p.quarantine_reason.as_deref().map(sanitize_reason),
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
                "quarantine_reason": s.quarantine_reason.as_deref().map(sanitize_reason),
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
                "quarantine_reason": a.quarantine_reason.as_deref().map(sanitize_reason),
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

/// The longest quarantine reason answered, in characters; a longer one is cut and ends in `…`.
const REASON_LIMIT: usize = 500;

/// A stored quarantine reason as `ci:inventory` answers it. Reasons are free text written by the Scale Set workers and
/// can name an order, run, session or Operation, or carry an upstream error. Credentials are redacted first, then
/// every identifier-like word (one holding a UUID, a run of 20 or more hex digits, or a dotted ID of 20 or more
/// characters such as an order ID or a JWT) is replaced, so stored records written before this read are covered too.
pub(crate) fn sanitize_reason(reason: &str) -> String {
    let redacted = orbit_redact::redact_credentials(reason);
    let mut out = String::with_capacity(redacted.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        // A sentence's closing dots are not part of the word.
        let core = word.trim_end_matches('.');
        if identifier_like(core) {
            out.push_str(orbit_redact::REDACTED);
            out.push_str(&word[core.len()..]);
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in redacted.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    if out.chars().count() > REASON_LIMIT {
        out = out.chars().take(REASON_LIMIT).collect::<String>() + "…";
    }
    out
}

/// Whether a word of letters, digits, `-`, `_` and `.` looks like an identifier rather than prose.
fn identifier_like(word: &str) -> bool {
    let bytes = word.as_bytes();
    let hyphenated_uuid = bytes.windows(36).any(|w| {
        w.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    });
    let mut hex_run = 0usize;
    let long_hex = bytes.iter().any(|b| {
        hex_run = if b.is_ascii_hexdigit() {
            hex_run + 1
        } else {
            0
        };
        hex_run >= 20
    });
    let dotted = word.len() >= 20 && word.matches('.').count() >= 2;
    hyphenated_uuid || long_hex || dotted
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
