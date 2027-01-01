use axum::{Json, extract::Path};
use futures::future::join_all;
use laravel::container::Inject;
use orbit_extension::{
    GitHubContentsAccess, Host, HostResult, InstanceFacts, ProjectFacts, Refusal,
};
use orbit_proto::{
    advisories::Feed,
    dependencies::{Inventory, Locked, Lockfile, Package},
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
    // null means unknown: the package is not proven to be of the public registry, its version cannot be compared, or its feed is
    // missing or too old to rule an advisory out.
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
    match read(&*host, &project).await? {
        Read::GitHub(source, inventory) => {
            let source = Source::Project {
                project_id: project.id,
                branch: source.branch,
                commit: source.commit,
            };
            report(&*host, source, inventory).await
        }
        Read::Checkout(checkout, inventory) => instance_report(&*host, checkout, inventory).await,
    }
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
    instance_report(&*host, instance, inventory).await
}

async fn instance_report(
    host: &dyn Host,
    instance: InstanceFacts,
    inventory: Inventory,
) -> HostResult<Json<Response>> {
    let source = Source::Instance {
        project_id: instance.project_id,
        instance_id: instance.id,
        branch: instance.branch,
    };
    report(host, source, inventory).await
}

/// Where a Project's lockfiles were read.
pub(super) enum Read {
    /// At GitHub, which everybody can do there.
    GitHub(ProjectSource, Inventory),
    /// In the Project's own checkout in the fleet.
    Checkout(InstanceFacts, Inventory),
}

/// Reads the lockfiles of `project`: at GitHub only if its repository is known to be public. For any other, the fleet's checkout
/// is the only source, and nobody outside hears of the Project, also when there is no checkout or it cannot be read.
pub(super) async fn read(host: &dyn Host, project: &ProjectFacts) -> HostResult<Read> {
    let refusal = match host.github_contents_access(project.id).await {
        Ok(access) => {
            let (source, inventory) = at_github(host, project, access).await?;
            return Ok(Read::GitHub(source, inventory));
        }
        Err(refusal) if refusal.code == "source.protected" => Refusal::conflict(
            "dependencies.checkout_required",
            "The Project's repository is not known to be public. Create its default Instance, so that Orbit can read the lockfiles in the fleet.",
        ),
        Err(refusal) if refusal.code == "source.github_app_required" => refusal,
        Err(refusal) => return Err(refusal),
    };
    let checkout = host
        .instance_named(project.id, DEFAULT_INSTANCE)
        .await?
        .ok_or(refusal)?;
    let inventory = host.instance_dependencies(&checkout).await?;
    Ok(Read::Checkout(checkout, inventory))
}

/// The lockfiles of the default branch of `project` and where they are, for the observation. A checkout counts only while it is on
/// that branch: another one says nothing about it.
pub(super) async fn default_branch(
    host: &dyn Host,
    project: &ProjectFacts,
    repository: &str,
) -> HostResult<(ProjectSource, Inventory)> {
    let (checkout, mut inventory) = match read(host, project).await? {
        Read::GitHub(source, inventory) => return Ok((source, inventory)),
        Read::Checkout(checkout, inventory) => (checkout, inventory),
    };
    let wanted = project.default_branch.clone().or(checkout.branch);
    let head = inventory
        .head
        .take()
        .and_then(|head| Some((head.branch?, head.commit)))
        .filter(|(branch, _)| wanted.as_ref().is_none_or(|wanted| wanted == branch));
    let Some((branch, commit)) = head else {
        return Err(Refusal::conflict(
            "dependencies.checkout_unusable",
            "The Project's default Instance is not on the default branch, or its agent does not tell where it is.",
        ));
    };
    let source = ProjectSource {
        repository: repository.to_owned(),
        branch,
        commit,
    };
    Ok((source, inventory))
}

async fn at_github(
    host: &dyn Host,
    project: &ProjectFacts,
    access: GitHubContentsAccess,
) -> HostResult<(ProjectSource, Inventory)> {
    let mut client = RepositoryClient::new(&access.api, &access.repository, access.token.expose())
        .map_err(github_error)?
        .with_caller("ext_tasks.dependencies")
        .without_conditional_reads()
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
    let mut files: Vec<(Lockfile, Locked)> = Vec::new();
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
    advisories::lookup(host, inventory).await
}
