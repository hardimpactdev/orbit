use axum::{Json, extract::Path};
use futures::future::join_all;
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, InstanceFacts, ProjectFacts, Refusal};
use orbit_proto::{
    advisories::Feed,
    dependencies::{Inventory, Lockfile, Package},
};
use serde::Serialize;

use super::advisories::{self, Matches};
use crate::github::{Error, RepositoryClient};

/// The Instance that holds a Project's own checkout.
const DEFAULT_INSTANCE: &str = "default";

#[derive(Serialize)]
pub(super) struct Response {
    data: Report,
}

#[derive(Serialize)]
struct Report {
    source: Source,
    lockfiles: Vec<String>,
    packages: Vec<PackageReport>,
    // The copies of the public feeds that the packages were matched in.
    advisory_feeds: Vec<Feed>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Source {
    Project {
        project_id: i64,
        branch: String,
        commit: String,
    },
    Instance {
        project_id: i64,
        instance_id: i64,
        branch: Option<String>,
    },
}

pub(super) struct ProjectSource {
    pub(super) repository: String,
    pub(super) branch: String,
    pub(super) commit: String,
}

#[derive(Serialize)]
struct PackageReport {
    #[serde(flatten)]
    package: Package,
    // null means unknown: the version cannot be compared, or its feed is missing or too old to rule an advisory out.
    advisory_ids: Option<std::collections::BTreeSet<String>>,
}

pub(super) async fn project(
    host: Inject<dyn Host>,
    Path(slug): Path<String>,
) -> HostResult<Json<Response>> {
    let project = host
        .project(&slug)
        .await?
        .ok_or_else(|| Refusal::new(404, "project.not_found", "The Project does not exist."))?;
    let (source, inventory) = match project_inventory(&*host, &project).await {
        Ok(read) => read,
        // Orbit may not read this source at GitHub, and asks nobody there about it: the fleet has a checkout.
        Err(refusal) if refusal.code == "source.github_app_required" => {
            return match host.instance_named(project.id, DEFAULT_INSTANCE).await? {
                Some(checkout) => instance_report(&*host, checkout).await,
                None => Err(refusal),
            };
        }
        Err(refusal) => return Err(refusal),
    };
    let source = Source::Project {
        project_id: project.id,
        branch: source.branch,
        commit: source.commit,
    };
    report(&*host, source, inventory).await
}

pub(super) async fn instance(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
) -> HostResult<Json<Response>> {
    let instance = host
        .instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "instance.not_found", "The Instance does not exist."))?;
    instance_report(&*host, instance).await
}

async fn instance_report(host: &dyn Host, instance: InstanceFacts) -> HostResult<Json<Response>> {
    let inventory = host.instance_dependencies(&instance).await?;
    let source = Source::Instance {
        project_id: instance.project_id,
        instance_id: instance.id,
        branch: instance.branch,
    };
    report(host, source, inventory).await
}

pub(super) async fn project_inventory(
    host: &dyn Host,
    project: &ProjectFacts,
) -> HostResult<(ProjectSource, Inventory)> {
    let access = host.github_contents_access(project.id).await?;
    let mut client = RepositoryClient::new(&access.api, &access.repository, access.token.expose())
        .map_err(github_error)?
        .with_caller("ext_tasks.dependencies")
        .with_priority(orbit_github_api::Priority::Background);
    if let Some(shared) = host.github_api() {
        client = client.with_github_api(shared);
    }
    let branch = match &project.default_branch {
        Some(branch) => branch.clone(),
        None => client.default_branch().await.map_err(github_error)?,
    };
    let commit = client.branch_head(&branch).await.map_err(github_error)?;
    // Every name is asked for, whatever is there: which requests GitHub gets says nothing about the inventory.
    let reads = join_all(Lockfile::ALL.map(|file| client.lockfile(&commit, file))).await;
    let mut files: Vec<(Lockfile, Vec<Package>)> = Vec::new();
    for (file, read) in Lockfile::ALL.into_iter().zip(reads) {
        if let Some(preferred) = file.preferred()
            && files.iter().any(|(present, _)| *present == preferred)
        {
            continue;
        }
        if let Some(bytes) = read.map_err(github_error)? {
            let packages = file.parse(&bytes).map_err(|error| {
                Refusal::new(422, "dependencies.lockfile_invalid", error.to_string())
            })?;
            files.push((file, packages));
        }
    }
    let inventory = Inventory::from_lockfiles(files);
    let source = ProjectSource {
        repository: access.repository,
        branch,
        commit,
    };
    Ok((source, inventory))
}

fn github_error(error: Error) -> Refusal {
    match error {
        Error::LockfileTooLarge(_) => {
            Refusal::new(422, "dependencies.lockfile_invalid", error.to_string())
        }
        _ => Refusal::new(
            502,
            "github.unavailable",
            format!("Could not read the Project lockfiles: {error}."),
        ),
    }
}

async fn report(
    host: &dyn Host,
    source: Source,
    inventory: Inventory,
) -> HostResult<Json<Response>> {
    let matches = advisory_matches(host, &inventory).await?;
    let packages = inventory
        .packages
        .into_iter()
        .zip(matches.packages)
        .map(|(package, known)| PackageReport {
            package,
            advisory_ids: known.advisory_ids,
        })
        .collect();
    Ok(Json(Response {
        data: Report {
            source,
            lockfiles: inventory.lockfiles,
            packages,
            advisory_feeds: matches.feeds,
        },
    }))
}

pub(super) async fn advisory_matches(
    host: &dyn Host,
    inventory: &Inventory,
) -> HostResult<Matches> {
    if !inventory.fits_reply() {
        return Err(Refusal::new(
            422,
            "dependencies.inventory_too_large",
            "The dependency inventory exceeds the reply limit.",
        ));
    }
    advisories::lookup(host, &inventory.packages).await
}
