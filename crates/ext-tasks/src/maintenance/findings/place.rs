//! The places that an advisory can affect, and what was observed at each. It reads what is recorded and asks no source and no node.

use std::collections::{BTreeMap, BTreeSet};

use orbit_extension::{Host, HostResult, ObservedPackage};
use orbit_proto::{
    advisories::{Catalog, Subject},
    dependencies::{Inventory, Lockfile, Manifest, Observed, Package},
    packages,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{database_error, sql};
use crate::maintenance::{
    dependencies::Standing,
    observe::{self, Snapshot, deployed},
};

/// The formulae of Homebrew's own tap that are built from a release of that very package, which the advisories name. Homebrew publishes
/// none of its own, so any other formula is unknown. The names alone prove nothing: `time` is another program than the crate.
const FORMULAE: [(&str, Catalog, &str); 10] = [
    ("bat", Catalog::Cargo, "bat"),
    ("composer", Catalog::Composer, "composer/composer"),
    ("eslint", Catalog::Npm, "eslint"),
    ("fd", Catalog::Cargo, "fd-find"),
    (
        "php-cs-fixer",
        Catalog::Composer,
        "friendsofphp/php-cs-fixer",
    ),
    ("pnpm", Catalog::Npm, "pnpm"),
    ("prettier", Catalog::Npm, "prettier"),
    ("ripgrep", Catalog::Cargo, "ripgrep"),
    ("typescript", Catalog::Npm, "typescript"),
    ("yarn", Catalog::Npm, "yarn"),
];
/// The archives that each distribution publishes itself. Its advisories say nothing of a package from any other.
const ARCHIVES: [(Catalog, &[&str]); 2] = [
    (
        Catalog::Debian,
        &["deb.debian.org", "security.debian.org", "ftp.debian.org"],
    ),
    (
        Catalog::Ubuntu,
        &[
            "archive.ubuntu.com",
            "security.ubuntu.com",
            "ports.ubuntu.com",
        ],
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    /// What the default branch of a Project has locked.
    Project(i64),
    Instance(i64),
    /// What the Tool Managers of a node installed.
    Node(String),
}

impl Place {
    /// The values of its three columns, of which two are `NULL`.
    pub(super) fn columns(&self) -> (Option<i64>, Option<i64>, Option<&str>) {
        match self {
            Self::Project(id) => (Some(*id), None, None),
            Self::Instance(id) => (None, Some(*id), None),
            Self::Node(id) => (None, None, Some(id)),
        }
    }

    /// The catalogs that can name a package here.
    pub(super) fn catalogs(&self) -> &'static [Catalog] {
        match self {
            Self::Project(_) | Self::Instance(_) => {
                &[Catalog::Composer, Catalog::Npm, Catalog::Cargo]
            }
            Self::Node(_) => &[
                Catalog::Composer,
                Catalog::Npm,
                Catalog::Cargo,
                Catalog::Debian,
                Catalog::Ubuntu,
            ],
        }
    }
}

/// An observed package that an advisory names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Component {
    /// The catalog that has its advisories. `None` when no published one is known to be about it.
    pub(super) catalog: Option<Catalog>,
    pub(super) name: String,
    pub(super) version: String,
    /// What the advisories call it: the source package of a distribution, or the upstream of a formula.
    pub(super) subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) release: Option<String>,
    /// The version of that, which is the one that they compare.
    pub(super) subject_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) architecture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) manager: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tool_id: Option<i64>,
    /// Whether it is installed. `None` when only a lockfile names it.
    pub(super) installed: Option<bool>,
    /// The records of package managers that have it as installed ([`Manifest::path`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) manifests: Vec<String>,
    /// The records that affect it, each with the version that it names as fixed.
    #[serde(default)]
    pub(super) advisories: BTreeMap<String, Option<String>>,
    /// Nothing proves any more that it is affected, and nothing proves that it is not.
    #[serde(default)]
    pub(super) unverified: bool,
    /// The observation that saw it last, while it is unverified. That of the finding can be a later one, of another component.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) observation: Option<Value>,
}

impl Component {
    /// What to ask of it. `None` when no catalog is known to be about it.
    pub(super) fn asked(&self) -> Option<Subject> {
        Some(Subject {
            catalog: self.catalog?,
            release: self.release.clone(),
            name: self.subject.clone(),
            version: self.subject_version.clone(),
            ids: BTreeSet::new(),
        })
    }

    /// What the records name it, for each release of a distribution apart.
    pub(super) fn package(&self) -> Option<String> {
        self.asked().map(|subject| package(&subject))
    }

    /// Whether `other` is the same package at this place, whatever its version.
    pub(super) fn is(&self, other: &Self) -> bool {
        let of = |one: &Self| {
            let names = (one.name.clone(), one.manager.clone());
            (names, one.architecture.clone(), one.ecosystem())
        };
        of(self) == of(other)
    }

    /// A lockfile has packages of several ecosystems, with a manager for none of them.
    fn ecosystem(&self) -> Option<Catalog> {
        self.catalog.filter(|_| self.manager.is_none())
    }
}

/// The package of `subject`, whatever its version.
pub(super) fn package(subject: &Subject) -> String {
    let catalog = match subject.catalog {
        Catalog::Composer => "composer",
        Catalog::Npm => "npm",
        Catalog::Cargo => "cargo",
        Catalog::Debian => "debian",
        Catalog::Ubuntu => "ubuntu",
        Catalog::KnownExploited => "known_exploited",
    };
    match &subject.release {
        Some(release) => format!("{catalog}:{release}/{}", subject.name),
        None => format!("{catalog}:{}", subject.name),
    }
}

/// One package that was observed, and what to ask of it. Without a subject nothing is known of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Part {
    pub(super) component: Component,
    pub(super) subject: Option<Subject>,
}

/// What was observed at a place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scan {
    pub(super) standing: Standing,
    /// What it comes from, as a finding refers to it.
    pub(super) evidence: Value,
    pub(super) parts: Vec<Part>,
    /// What tells whether a package of an Instance is gone. `None` at any other place, whose list is complete when it is there.
    pub(super) installation: Option<Installation>,
}

/// What an observation of an Instance has read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Installation {
    /// The ecosystems with a lockfile.
    pub(super) locked: BTreeSet<Catalog>,
    pub(super) observed: Observed,
}

impl Scan {
    /// Whether it would have `component` if that was still there.
    pub(super) fn covers(&self, component: &Component) -> bool {
        let installation = self.installation.as_ref();
        installation.is_none_or(|installation| installation.covers(component))
    }
}

impl Installation {
    /// Whether what had `component` was read again, or the whole folder that it was in is gone. A file that is not there, be it a
    /// lockfile or a record of what is installed, tells nothing of the packages, and neither stands in for the other.
    fn covers(&self, component: &Component) -> bool {
        let observed = &self.observed;
        let records = Manifest::ALL.into_iter();
        let records = records.filter(|record| component.catalog == Some(record.ecosystem().into()));
        let is_read = |path: &str| {
            observed
                .installed
                .iter()
                .any(|record| record.manifest == path)
        };
        if records
            .clone()
            .any(|record| observed.gone.iter().any(|folder| folder == record.folder()))
        {
            return true;
        }
        if !component.manifests.is_empty() {
            return component.manifests.iter().all(|path| is_read(path));
        }
        // Only a lockfile had it. Where that did not say whether it is installed, a record that is there and was not read could.
        let is_unread = |record: Manifest| {
            !is_read(record.path()) && !observed.absent.iter().any(|path| path == record.path())
        };
        let is_locked = component
            .catalog
            .is_some_and(|catalog| self.locked.contains(&catalog));
        if component.installed == Some(false) && is_locked {
            return true;
        }
        let mut told = records.clone().map(|record| is_read(record.path()));
        !records.clone().any(is_unread) && (is_locked || told.any(|is_read| is_read))
    }
}

/// Every place with a recorded observation, and a text that changes whenever that does.
pub(super) async fn all(host: &dyn Host) -> HostResult<Vec<(Place, String)>> {
    let projects = revisions(
        "SELECT o.project_id, json_array(o.repository, o.branch, o.commit_sha, s.read_commit)
         FROM task_project_observations o LEFT JOIN task_project_sources s USING (project_id) ORDER BY 1",
    );
    // A feature or task Instance has no observation, and neither has one that became such an Instance.
    let instances = revisions(
        "SELECT o.instance_id, json_array(o.observed_deployment_id, o.observed_at, o.deployment_id)
         FROM task_instance_observations o JOIN instances i ON i.id = o.instance_id
         WHERE o.inventory IS NOT NULL AND (i.kind = 'production' OR i.name = 'default') ORDER BY 1",
    );
    let projects = projects.await?.into_iter();
    let projects = projects.map(|(id, revision)| (Place::Project(id), revision));
    let instances = instances.await?.into_iter();
    let instances = instances.map(|(id, revision)| (Place::Instance(id), revision));
    let nodes = host.package_observations().await?.into_iter();
    let nodes = nodes.map(|(node, revision)| (Place::Node(node), revision));
    Ok(projects.chain(instances).chain(nodes).collect())
}

async fn revisions(statement: &'static str) -> HostResult<Vec<(i64, String)>> {
    let rows = sql(statement)?.select().await.map_err(database_error)?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<laravel::Result<_>>()
        .map_err(database_error)
}

/// What is recorded of `place`. `None` when that is of another source than the configured one, or gone.
pub(super) async fn scan(host: &dyn Host, place: &Place) -> HostResult<Option<Scan>> {
    match place {
        Place::Project(id) => {
            let Some(project) = host.project_by_id(*id).await? else {
                return Ok(None);
            };
            let Some(Snapshot { source, inventory }) = observe::recorded(&project).await? else {
                return Ok(None);
            };
            let standing = observe::standing(*id, &source, &inventory).await?;
            Ok(Some(Scan {
                standing,
                evidence: json!({
                    "type": "lockfiles", "branch": source.branch, "commit": source.commit,
                    "lockfiles": inventory.lockfiles,
                }),
                parts: locked(&inventory, None),
                installation: None,
            }))
        }
        Place::Instance(id) => {
            let Some(recorded) = deployed::evidence(host, *id).await? else {
                return Ok(None);
            };
            let observed = recorded.observed.as_ref();
            Ok(Some(Scan {
                standing: recorded.standing,
                evidence: json!({
                    "type": "deployment", "deployment_id": recorded.deployment_id,
                    "commit": observed.and_then(|observed| observed.commit.as_ref()),
                    "release": observed.and_then(|observed| observed.release.as_ref()),
                    "observed_at": recorded.observed_at,
                    "lockfiles": recorded.inventory.lockfiles,
                }),
                parts: locked(&recorded.inventory, observed),
                installation: Some(Installation {
                    locked: with_lockfile(&recorded.inventory),
                    observed: recorded.observed.unwrap_or_default(),
                }),
            }))
        }
        Place::Node(id) => {
            let packages = host.observed_packages(id).await?;
            let observed_at = packages.iter().map(|package| package.observed_at).max();
            Ok(Some(Scan {
                standing: Standing::Confirmed,
                evidence: json!({"type": "packages", "observed_at": observed_at}),
                parts: packages.iter().flat_map(installed).collect(),
                installation: None,
            }))
        }
    }
}

/// The ecosystems that `inventory` has a lockfile of.
fn with_lockfile(inventory: &Inventory) -> BTreeSet<Catalog> {
    let files = Lockfile::ALL.into_iter();
    let files = files.filter(|file| inventory.lockfiles.iter().any(|name| name == file.name()));
    files.map(|file| file.ecosystem().into()).collect()
}

/// The packages of the lockfiles, and with `observed` those that are installed without one.
fn locked(inventory: &Inventory, observed: Option<&Observed>) -> Vec<Part> {
    let records = || observed.iter().flat_map(|observed| &observed.installed);
    let part = |package: &Package, installed, manifests| {
        let catalog = Catalog::from(package.ecosystem);
        let subject = Subject {
            catalog,
            release: None,
            name: package.name.clone(),
            version: package.version.clone(),
            ids: BTreeSet::default(),
        };
        Part {
            component: Component {
                catalog: Some(catalog),
                name: package.name.clone(),
                version: package.version.clone(),
                subject: package.name.clone(),
                release: None,
                subject_version: package.version.clone(),
                architecture: None,
                manager: None,
                tool_id: None,
                installed,
                manifests,
                advisories: BTreeMap::new(),
                unverified: false,
                observation: None,
            },
            subject: inventory.is_public(package).then_some(subject),
        }
    };
    let locked = inventory.packages.iter().map(|package| {
        let same =
            |other: &Package| (&other.name, &other.version) == (&package.name, &package.version);
        let mut records = records()
            .filter(|record| record.ecosystem == package.ecosystem)
            .peekable();
        let is_known = records.peek().is_some();
        let has = records.filter(|record| !record.missing.iter().any(same));
        let has: Vec<_> = has.map(|record| record.manifest.clone()).collect();
        part(package, is_known.then_some(!has.is_empty()), has)
    });
    // Two managers can have installed the same.
    let mut extra: BTreeMap<&Package, Vec<String>> = BTreeMap::new();
    for record in records() {
        for package in &record.extra {
            let manifests = extra.entry(package).or_default();
            manifests.push(record.manifest.clone());
        }
    }
    let extra = extra.into_iter();
    locked
        .chain(extra.map(|(package, manifests)| part(package, Some(true), manifests)))
        .collect()
}

/// Each installed version of a package of a Tool Manager.
fn installed(package: &ObservedPackage) -> Vec<Part> {
    let parts = package.installed.iter().map(|one| {
        let subject = subject(&package.manager, &package.name, one);
        let asked = subject.as_ref();
        Part {
            component: Component {
                catalog: asked.map(|subject| subject.catalog),
                name: package.name.clone(),
                version: one.version.clone(),
                subject: asked.map_or(&package.name, |subject| &subject.name).clone(),
                release: asked.and_then(|subject| subject.release.clone()),
                subject_version: asked
                    .map_or(&one.version, |subject| &subject.version)
                    .clone(),
                architecture: one.architecture.clone(),
                manager: Some(package.manager.clone()),
                tool_id: Some(package.tool_id),
                installed: Some(true),
                manifests: Vec::new(),
                advisories: BTreeMap::new(),
                unverified: false,
                observation: None,
            },
            subject,
        }
    });
    parts.collect()
}

/// What the advisories call an installed package. `None` when nothing proves that they are about it: then it is unknown, whatever its
/// name. So are the packages of a Tool Manager that does not tell its registry, and everything by Apple, which documents its fixes by
/// the build of a system that nobody observes here.
pub(super) fn subject(manager: &str, name: &str, one: &packages::Installed) -> Option<Subject> {
    let source = one.source.as_ref()?;
    let version = source.version.clone()?;
    match manager {
        "apt" => {
            let (name, release) = one.release.as_deref()?.rsplit_once(' ')?;
            let catalog = match name {
                "Debian GNU/Linux" => Catalog::Debian,
                "Ubuntu" => Catalog::Ubuntu,
                _ => return None,
            };
            is_of_archive(catalog, one).then(|| Subject {
                catalog,
                release: Some(release.to_owned()),
                name: source.name.clone(),
                version,
                ids: BTreeSet::default(),
            })
        }
        "brew" => {
            let own = one
                .provenance
                .iter()
                .any(|from| from.origin == "homebrew/core");
            let mut formulae = FORMULAE.iter().filter(|_| own);
            let (_, catalog, upstream) = formulae.find(|(formula, ..)| *formula == name)?;
            Some(Subject {
                catalog: *catalog,
                release: None,
                name: (*upstream).to_owned(),
                version,
                ids: BTreeSet::default(),
            })
        }
        _ => None,
    }
}

/// Whether the distribution itself published the installed version. Its archive drops a version once there is a newer one, and then
/// offers that as the candidate. Where another archive offers it too, it is not known which one it is from.
fn is_of_archive(catalog: Catalog, one: &packages::Installed) -> bool {
    let hosts = ARCHIVES.iter().find(|(of, _)| *of == catalog);
    let hosts = hosts.map_or(&[][..], |(_, hosts)| *hosts);
    let is_own = |from: &packages::Origin| {
        let host = from.origin.split_once("://").map_or("", |(_, rest)| rest);
        let host = host.split(['/', ':']).next().unwrap_or_default();
        // `de.archive.ubuntu.com` is a mirror under the same name.
        let mut hosts = hosts.iter();
        hosts.any(|own| {
            let rest = host.strip_suffix(own);
            rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
    };
    let offered = one.candidate.iter().flatten();
    let offered = offered.flat_map(|candidate| &candidate.provenance);
    if one.provenance.is_empty() {
        let mut offered = offered.peekable();
        offered.peek().is_some() && offered.all(is_own)
    } else {
        one.provenance.iter().all(is_own)
    }
}
