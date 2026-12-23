use std::collections::BTreeMap;

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::header,
    response::Response,
};
use futures::{StreamExt, stream};
use laravel::{container::Inject, db::Connection};
use orbit_extension::{Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    disabled, ensure_running, lock_key, process,
    store::{self, Place, Runner},
    teardown,
};
use crate::SLUG;

const MAX_PLACES: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Configuration {
    projects: Vec<Option<i64>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct Listing {
    data: Vec<PlaceView>,
}

#[derive(Debug, Serialize)]
struct PlaceView {
    node: String,
    place: u32,
    proof_copy: Option<Uuid>,
    retiring: bool,
    runner: Option<RunnerView>,
}

#[derive(Debug, Serialize)]
struct RunnerView {
    project_id: i64,
    repository: String,
    name: String,
    process_id: Option<i64>,
    status: String,
    runtime_status: Option<String>,
    error_code: Option<&'static str>,
}

pub(crate) async fn list(
    host: Inject<dyn Host>,
) -> HostResult<([(header::HeaderName, &'static str); 1], Json<Listing>)> {
    let places = store::list(&host.database()?, None).await?;
    let host = &*host;
    let data: Vec<HostResult<_>> = stream::iter(places)
        .map(|place| view(host, place))
        .buffered(16)
        .collect()
        .await;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(Listing {
            data: data.into_iter().collect::<HostResult<_>>()?,
        }),
    ))
}

async fn view(host: &dyn Host, place: Place) -> HostResult<PlaceView> {
    let runner = if let Some(runner) = &place.runner {
        let record = process(host, &place, runner).await?;
        let (runtime_status, error_code) = match &record {
            Some(process) => match host.docker_process_state(process).await {
                Ok(runtime) => (runtime.or_else(|| Some("absent".into())), None),
                Err(_) => (None, Some("process.runtime_unavailable")),
            },
            None => (None, None),
        };
        Some(RunnerView {
            project_id: runner.project,
            name: runner.name.clone(),
            repository: runner.repository.clone(),
            status: record
                .as_ref()
                .map_or_else(|| "absent".into(), |process| process.status.clone()),
            process_id: record.map(|process| process.id),
            runtime_status,
            error_code,
        })
    } else {
        None
    };
    Ok(PlaceView {
        node: place.node,
        place: place.number,
        proof_copy: place.proof_copy,
        retiring: place.retiring,
        runner,
    })
}

pub(crate) async fn configure(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
    input: Result<Json<Configuration>, JsonRejection>,
) -> HostResult<Response> {
    let Json(input) = input
        .ok()
        .filter(|input| input.projects.len() <= MAX_PLACES && input.projects.iter().flatten().all(|id| *id > 0))
        .ok_or_else(|| Refusal::new(
            422,
            "validation.failed",
            "Give up to 64 CI places as a list of positive Project IDs or null for proof-only places.",
        ))?;
    let lock = host.try_lock(SLUG, &lock_key(&node))?;
    let facts = host
        .node(&node)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", "Node not found."))?;
    if facts.platform != "linux" || !facts.online {
        return Err(Refusal::conflict(
            "ci.node_unavailable",
            "Select an online Linux node.",
        ));
    }
    let db = host.database()?;
    let desired = desired(&*host, node, input.projects).await?;
    let job_host = host.clone();
    host.start_operation(
        "ci.runners_reconcile",
        lock,
        Box::pin(async move { apply(&*job_host, &db, &facts.name, desired).await }),
    )
    .await
}

async fn desired(
    host: &dyn Host,
    node: String,
    projects: Vec<Option<i64>>,
) -> HostResult<BTreeMap<u32, Place>> {
    let mut desired = BTreeMap::new();
    for (number, id) in (1..).zip(projects) {
        let runner = if let Some(id) = id {
            let project = host.project_by_id(id).await?.ok_or_else(|| {
                Refusal::new(404, "not_found", format!("Project {id} not found."))
            })?;
            let repository = project.github_repository.ok_or_else(|| {
                Refusal::conflict(
                    "source.github_app_required",
                    format!("Project {id} has no GitHub App repository."),
                )
            })?;
            Some(Runner {
                project: id,
                repository,
                name: format!("orbit-ci-{}", Uuid::new_v4().simple()),
            })
        } else {
            None
        };
        desired.insert(
            number,
            Place {
                node: node.clone(),
                number,
                runner,
                proof_copy: None,
                retiring: false,
            },
        );
    }
    Ok(desired)
}

fn assignment(place: &Place) -> Option<(i64, &str)> {
    place
        .runner
        .as_ref()
        .map(|runner| (runner.project, runner.repository.as_str()))
}

fn retained(desired: &BTreeMap<u32, Place>, current: &Place) -> bool {
    !current.retiring
        && desired
            .get(&current.number)
            .is_some_and(|place| assignment(place) == assignment(current))
}

async fn apply(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    mut desired: BTreeMap<u32, Place>,
) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Err(disabled());
    }
    let current = store::list(db, Some(node)).await?;
    if current
        .iter()
        .any(|place| place.proof_copy.is_some() && !retained(&desired, place))
    {
        return Err(Refusal::conflict(
            "ci.place_held",
            "A proof copy still holds a changed CI place.",
        ));
    }
    for place in current {
        if retained(&desired, &place) {
            desired.insert(place.number, place);
        } else {
            store::retire(db, &place).await?;
            teardown(host, &place).await?;
            store::delete(db, &place).await?;
        }
    }

    let existing = store::list(db, Some(node)).await?;
    for (number, place) in desired {
        if !existing.iter().any(|current| current.number == number) {
            store::insert(db, &place).await?;
        }
        if let Some(runner) = place.runner.as_ref().filter(|_| place.proof_copy.is_none()) {
            ensure_running(host, &place, runner).await?;
        }
    }
    Ok(())
}
