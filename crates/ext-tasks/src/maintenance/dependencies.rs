use axum::{Json, extract::Path};
use futures::future::try_join_all;
use laravel::container::Inject;
use orbit_extension::{Host, HostResult, ProjectFacts, Refusal};
use orbit_proto::dependencies::{Inventory, Lockfile, Package};
use serde::Serialize;

use super::advisories;
use crate::github::{Error, RepositoryClient};

#[derive(Serialize)]
pub(super) struct Response {
    data: Report,
}

#[derive(Serialize)]
struct Report {
    source: Source,
    lockfiles: Vec<String>,
    packages: Vec<PackageReport>,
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
    // null means the lockfile did not supply a version that OSV can check.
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
    let (source, inventory) = project_inventory(&*host, &project).await?;
    let source = Source::Project {
        project_id: project.id,
        branch: source.branch,
        commit: source.commit,
    };
    report(source, inventory).await
}

pub(super) async fn instance(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
) -> HostResult<Json<Response>> {
    let instance = host
        .instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "instance.not_found", "The Instance does not exist."))?;
    let inventory = host.instance_dependencies(&instance).await?;
    let source = Source::Instance {
        project_id: instance.project_id,
        instance_id: instance.id,
        branch: instance.branch,
    };
    report(source, inventory).await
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
    let files = try_join_all(
        Lockfile::ALL
            .into_iter()
            .filter(|file| file.preferred().is_none())
            .map(|file| read_lockfile(&client, &commit, file)),
    )
    .await?;
    let inventory = Inventory::from_lockfiles(files.into_iter().flatten());
    let source = ProjectSource {
        repository: access.repository,
        branch,
        commit,
    };
    Ok((source, inventory))
}

async fn read_lockfile(
    client: &RepositoryClient,
    commit: &str,
    file: Lockfile,
) -> HostResult<Option<(Lockfile, Vec<Package>)>> {
    let (file, bytes) =
        if let Some(bytes) = client.lockfile(commit, file).await.map_err(github_error)? {
            (file, bytes)
        } else {
            let Some(alternate) = Lockfile::ALL
                .into_iter()
                .find(|candidate| candidate.preferred() == Some(file))
            else {
                return Ok(None);
            };
            let Some(bytes) = client
                .lockfile(commit, alternate)
                .await
                .map_err(github_error)?
            else {
                return Ok(None);
            };
            (alternate, bytes)
        };
    let packages = file
        .parse(&bytes)
        .map_err(|error| Refusal::new(422, "dependencies.lockfile_invalid", error.to_string()))?;
    Ok(Some((file, packages)))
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

async fn report(source: Source, inventory: Inventory) -> HostResult<Json<Response>> {
    let matches = advisory_matches(&inventory).await?;
    let packages = inventory
        .packages
        .into_iter()
        .zip(matches)
        .map(|(package, advisory_ids)| PackageReport {
            package,
            advisory_ids,
        })
        .collect();
    Ok(Json(Response {
        data: Report {
            source,
            lockfiles: inventory.lockfiles,
            packages,
        },
    }))
}

pub(super) async fn advisory_matches(
    inventory: &Inventory,
) -> HostResult<Vec<Option<std::collections::BTreeSet<String>>>> {
    if !inventory.fits_reply() {
        return Err(Refusal::new(
            422,
            "dependencies.inventory_too_large",
            "The dependency inventory exceeds the reply limit.",
        ));
    }
    advisories::lookup(&inventory.packages).await
}
