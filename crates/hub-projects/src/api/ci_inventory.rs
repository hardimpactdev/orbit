//! `GET /api/v1/ci/inventory` (`ci:inventory`): the fleet's CI runner inventory in one read.
//!
//! - `organizations`: each stored organization installation's self-hosted runners, read with an installation token
//!   that holds only `organization_self_hosted_runners: read`. A suspended installation is listed without a GitHub
//!   call.
//! - `repositories`: each observed Actions source whose `owner/name` the Hub knows, read with a token for that
//!   one repository ID that holds only `administration: read`. A repository whose installation is suspended is listed
//!   without a GitHub call or a cached listing.
//! - `scalesets`: the non-cleaned Linux Scale Set proofs and native macOS Scale Sets and assignments in SQLite.
//! - `actions`: the observed Actions sources and their active and recent jobs in SQLite.
//!
//! Each listing GitHub answers is kept in SQLite as far as it says since when each runner is online or offline
//! ([`db::ci_runners`]), so one that fails later can still name the time of the last good read.
//!
//! The GitHub listings run [`inventory::CONCURRENCY`] at a time under one [`GITHUB_DEADLINE`], so a stalled GitHub
//! never costs the stored inventory. One organization or repository GitHub refuses carries its own status and never
//! fails the read. Without a GitHub
//! App the read still answers the SQLite parts. No token, JWT, session, order or JIT configuration is in the answer.
//! The read starts no Operation and writes nothing else; it is separate from Tasks' `ci:runners`.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use axum::{
    http::header,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_extension::{Host, ci_places::CiPlaces};
use orbit_hub_core::db::{
    self, actions as adb,
    ci_runners::{self, Listed, Seen},
    scaleset as sdb, scaleset_macos as mdb,
};
use serde_json::{Value, json};

use super::{
    ApiResult,
    ci_jobs::view,
    ci_machines::{Place, Registration, node_of},
    ci_repositories::repository_names,
    data,
};
use crate::AppState;
use crate::github::{
    Credentials,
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
        let mut listings: Vec<(Value, Listed, Option<Target>)> = Vec::new();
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
            listings.push((entry, Listed::Organization(installation.id), target));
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
            listings.push((entry, Listed::Repository(source.repository_id), target));
        }

        let credentials = Credentials::new(app.identity.app_id, app.private_key.into_inner());
        let targets: Vec<Target> = listings.iter().filter_map(|(.., t)| t.clone()).collect();
        let deadline = tokio::time::Instant::now() + GITHUB_DEADLINE;
        let mut reads = inventory::runners_all(&state.github_api, &credentials, &targets, deadline)
            .await
            .into_iter();
        let mut answers = Vec::with_capacity(listings.len());
        for (entry, listed, target) in listings {
            let failed = RunnerRead::failed;
            let read = match target {
                Some(_) => reads
                    .next()
                    .unwrap_or_else(|| failed(ReadStatus::Unavailable)),
                None => failed(ReadStatus::Suspended),
            };
            if read.status == ReadStatus::Ok {
                let seen: Vec<Seen> = read.runners.iter().map(seen).collect();
                ci_runners::record(listed, &seen, read.whole, read.read_at).await?;
            }
            answers.push((entry, listed, read));
        }

        let answered = ci_runners::answered().await?;
        let since: HashMap<_, _> = ci_runners::known()
            .await?
            .into_iter()
            .map(|one| ((one.listed, one.id), (one.status, one.since)))
            .collect();
        let machines = ci_runners::machines().await?;
        let registrations = registrations(&proofs, &assignments).await?;
        for (index, (mut entry, listed, read)) in answers.into_iter().enumerate() {
            let place = match listed {
                Listed::Organization(_) => entry["account"].as_str().map(Place::Organization),
                Listed::Repository(_) => entry["repository"].as_str().map(Place::Repository),
            };
            let runners: Vec<Value> = read
                .runners
                .iter()
                .map(|runner| {
                    let mut shown = json!(runner);
                    // A newer listing can have been kept meanwhile. Its time is not that of this state.
                    let state = since.get(&(listed, runner.id));
                    let state = state.filter(|(status, _)| *status == runner.status);
                    shown["since"] = json!(state.map(|(_, since)| since));
                    shown["node"] = json!(place.and_then(|place| node_of(
                        &runner.name,
                        &runner.labels,
                        &runner.os,
                        place,
                        &registrations,
                        &machines,
                    )));
                    shown
                })
                .collect();
            entry["status"] = json!(read.status);
            entry["error_code"] = json!(read.status.error_code());
            entry["observed_at"] = json!(answered.get(&listed));
            entry["runners"] = json!(runners);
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
        .map(|job| view(job, names.get(&job.repository_id).map(String::as_str)))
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

fn seen(runner: &inventory::Runner) -> Seen {
    Seen {
        id: runner.id,
        name: runner.name.clone(),
        labels: runner.labels.clone(),
        status: runner.status.clone(),
    }
}

/// The runners that Orbit registered itself: those of the Scale Sets, and those in the runner places of Tasks.
async fn registrations(
    proofs: &[sdb::ProofSummary],
    assignments: &[mdb::AssignmentSummary],
) -> ApiResult<Vec<Registration>> {
    let proofs = proofs.iter().map(|one| {
        (
            &one.runner_name,
            &one.repository,
            &one.organization,
            &one.node,
        )
    });
    let assignments = assignments.iter().map(|one| {
        (
            &one.runner_name,
            &one.repository,
            &one.organization,
            &one.node,
        )
    });
    let mut all: Vec<Registration> = proofs
        .chain(assignments)
        .filter_map(|(runner, repository, organization, node)| {
            Some(Registration {
                runner: runner.clone()?,
                repository: repository.clone(),
                organization: Some(organization.clone()),
                node: node.clone(),
            })
        })
        .collect();
    // Without Tasks nobody has a runner place.
    if let Ok(places) = laravel::resolve::<dyn CiPlaces>().await {
        let host = laravel::resolve::<dyn Host>().await?;
        let placed = places.runners(&*host).await?.into_iter();
        all.extend(placed.map(|one| Registration {
            runner: one.name,
            repository: one.repository,
            organization: None,
            node: one.node,
        }));
    }
    Ok(all)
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

#[cfg(test)]
#[path = "ci_inventory_tests.rs"]
mod tests;
