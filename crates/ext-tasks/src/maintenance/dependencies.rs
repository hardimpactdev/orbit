//! Reads of a Project's and an Instance's dependencies, and how an observation finds those of a Project.
//!
//! A read answers from what is recorded ([`observe`]), and has only the Metrics node match it. It asks no source and no node that has
//! an Instance, and starts no Operation.

use axum::{Json, extract::Path};
use futures::future::join_all;
use laravel::container::Inject;
use orbit_extension::{GitHubContentsAccess, Host, HostResult, ProjectFacts, Refusal};
use orbit_proto::{
    advisories::Feed,
    dependencies::{Inventory, Lockfile, Package},
};
use serde::Serialize;

use super::{
    advisories::{self, Matches},
    findings::{self, Findings},
    observe::{self, Snapshot, deployed},
};
use crate::github::{Error, RepositoryClient};

/// The Instance that holds a Project's own checkout.
const DEFAULT_INSTANCE: &str = "default";
const CHECKOUT_REQUIRED: &str = "dependencies.checkout_required";
const CHECKOUT_UNUSABLE: &str = "dependencies.checkout_unusable";
const WORKSPACE_UNAVAILABLE: &str = "instance.workspace_unavailable";
/// Why there is no checkout to read. None of it depends on what a lockfile has.
const UNUSABLE: [&str; 3] = [CHECKOUT_REQUIRED, CHECKOUT_UNUSABLE, WORKSPACE_UNAVAILABLE];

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
    // What Tasks keeps of the advisories that affect this source, and nothing of any other place.
    advisory_findings: Findings,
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

/// Whether an inventory is proven to be of what it is given for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    Confirmed,
    /// It is stale, or nothing tells which commit it is of.
    Unproven,
}

pub(super) struct ProjectSource {
    pub(super) branch: String,
    pub(super) commit: String,
    /// Whether it was read at the public repository, which tells where the branch is.
    pub(super) public: bool,
}

#[derive(Serialize)]
struct PackageReport {
    #[serde(flatten)]
    package: Package,
    // null means unknown: the inventory is stale, the package is not proven to be of the public registry, its version cannot be
    // compared, or its feed is missing or too old to rule an advisory out.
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
    let Some(Snapshot { source, inventory }) = observe::recorded(&project).await? else {
        let checkout = host.instance_named(project.id, DEFAULT_INSTANCE).await?;
        return Err(match checkout {
            Some(_) => Refusal::conflict(
                CHECKOUT_UNUSABLE,
                "No dependency inventory of the Project is recorded yet. Orbit records one when it can read the default branch.",
            ),
            None => Refusal::conflict(
                CHECKOUT_REQUIRED,
                "No dependency inventory of the Project is recorded yet. Create its default Instance, so that Orbit can read the lockfiles in the fleet.",
            ),
        });
    };
    let standing = observe::standing(project.id, &source, &inventory).await?;
    let findings = findings::of_project(&*host, project.id, standing).await?;
    let source = Source::Project {
        project_id: project.id,
        branch: source.branch,
        commit: source.commit,
    };
    report(&*host, source, inventory, Standing::Confirmed, findings).await
}

/// What is recorded of the Instance itself. The inventory of its Project is never given for it: that proves nothing of what runs.
pub(super) async fn instance(
    host: Inject<dyn Host>,
    Path(id): Path<i64>,
) -> HostResult<Json<Response>> {
    let instance = host
        .instance(id)
        .await?
        .ok_or_else(|| Refusal::new(404, "instance.not_found", "The Instance does not exist."))?;
    let (inventory, standing) = deployed::recorded(&*host, id).await?.ok_or_else(|| {
        Refusal::conflict(
            WORKSPACE_UNAVAILABLE,
            "No dependency inventory of the Instance is recorded. Orbit records one after a successful deployment of a production Instance or a Project's default.",
        )
    })?;
    let findings = findings::of_instance(&*host, id, standing).await?;
    let source = Source::Instance {
        project_id: instance.project_id,
        instance_id: instance.id,
        branch: instance.branch,
    };
    report(&*host, source, inventory, standing, findings).await
}

/// The lockfiles that are committed on the default branch of `project`, and the commit.
///
/// The Project's own checkout in the fleet comes first, and nobody outside is asked then, also when its lockfiles are refused: a
/// request would tell something of what they have. Without a usable checkout, GitHub is asked, but only if it says that the
/// repository is public. Of any other source it never hears. If that is still at the commit of `known`, which was read there, its
/// inventory is reused.
pub(super) async fn default_branch(
    host: &dyn Host,
    project: &ProjectFacts,
    known: Option<&Snapshot>,
) -> HostResult<(ProjectSource, Inventory)> {
    let unusable = match in_fleet(host, project).await {
        Err(refusal) if UNUSABLE.contains(&refusal.code) => refusal,
        decided => return decided,
    };
    match host.github_contents_access(project.id).await {
        Ok(access) => at_github(host, project, access, known).await,
        Err(refusal) if refusal.code == "source.protected" => Err(unusable),
        Err(refusal) if refusal.code == "source.github_app_required" => {
            let missing = unusable.code == CHECKOUT_REQUIRED;
            Err(if missing { refusal } else { unusable })
        }
        Err(refusal) => Err(refusal),
    }
}

/// The branch that `project` is configured for, or that its own checkout is for. `None` when only GitHub knows it.
pub(super) async fn configured_branch(
    host: &dyn Host,
    project: &ProjectFacts,
) -> HostResult<Option<String>> {
    if project.default_branch.is_some() {
        return Ok(project.default_branch.clone());
    }
    let checkout = host.instance_named(project.id, DEFAULT_INSTANCE).await?;
    Ok(checkout.and_then(|checkout| checkout.branch))
}

/// What is committed in the checkout of the default Instance. It counts only while that is on the default branch.
async fn in_fleet(
    host: &dyn Host,
    project: &ProjectFacts,
) -> HostResult<(ProjectSource, Inventory)> {
    let checkout = host
        .instance_named(project.id, DEFAULT_INSTANCE)
        .await?
        .ok_or_else(|| {
            Refusal::conflict(
                CHECKOUT_REQUIRED,
                "The Project's repository is not public. Create its default Instance, so that Orbit can read the lockfiles in the fleet.",
            )
        })?;
    let unusable = |message| Refusal::conflict(CHECKOUT_UNUSABLE, message);
    let wanted = project.default_branch.as_ref().or(checkout.branch.as_ref());
    let wanted = wanted
        .ok_or_else(|| unusable("The branch of the Project's default Instance is not known."))?;
    // A call that fails on its own can do so for the size of a lockfile, so a node that is away is found out before.
    let node = host.node(&checkout.node).await?;
    if !node.is_some_and(|node| node.online) {
        return Err(unusable(
            "The node of the Project's default Instance is offline.",
        ));
    }
    let mut inventory = host.committed_dependencies(&checkout, wanted).await?;
    let head = inventory.head.take();
    let head = head.and_then(|head| Some((head.branch?, head.commit)));
    let (branch, commit) = head.filter(|(branch, _)| branch == wanted).ok_or_else(|| {
        unusable(
            "The Project's default Instance is not on the default branch, or its agent does not tell where it is.",
        )
    })?;
    let source = ProjectSource {
        branch,
        commit,
        public: false,
    };
    Ok((source, inventory))
}

async fn at_github(
    host: &dyn Host,
    project: &ProjectFacts,
    access: GitHubContentsAccess,
    known: Option<&Snapshot>,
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
    let source = ProjectSource {
        branch,
        commit,
        public: true,
    };
    if let Some(known) = known.filter(|known| known.source.commit == source.commit) {
        return Ok((source, known.inventory.clone()));
    }
    // Every name is asked for, whatever is there: which requests GitHub gets says nothing about the inventory.
    let reads = join_all(Lockfile::ALL.map(|file| client.lockfile(&source.commit, file))).await;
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
    within_limit(&inventory)?;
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

/// Of an inventory that is not confirmed, a package without an advisory is unknown, and not clean.
async fn report(
    host: &dyn Host,
    source: Source,
    inventory: Inventory,
    standing: Standing,
    advisory_findings: Findings,
) -> HostResult<Json<Response>> {
    let matches = advisory_matches(host, &inventory).await?;
    let packages = inventory
        .packages
        .into_iter()
        .zip(matches.packages)
        .map(|(package, known)| PackageReport {
            // Its unknown coverage says that.
            package: Package {
                unverified: false,
                ..package
            },
            advisory_ids: known
                .advisory_ids
                .filter(|ids| standing == Standing::Confirmed || !ids.is_empty()),
        })
        .collect();
    Ok(Json(Response {
        data: Report {
            source,
            lockfiles: inventory.lockfiles,
            packages,
            advisory_feeds: matches.feeds,
            advisory_findings,
        },
    }))
}

pub(super) async fn advisory_matches(
    host: &dyn Host,
    inventory: &Inventory,
) -> HostResult<Matches> {
    within_limit(inventory)?;
    advisories::lookup(host, inventory).await
}

fn within_limit(inventory: &Inventory) -> HostResult<()> {
    if inventory.fits_reply() {
        return Ok(());
    }
    Err(Refusal::new(
        422,
        "dependencies.inventory_too_large",
        "The dependency inventory exceeds the reply limit.",
    ))
}
