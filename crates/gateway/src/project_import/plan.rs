//! Read the source Gateway settings and match its defaults to existing Incus snapshots.

use std::collections::BTreeMap;
#[cfg(any(test, target_os = "linux"))]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(any(test, target_os = "linux"))]
use anyhow::Context;
use anyhow::{Result, ensure};
use chrono::Utc;
use serde::Deserialize;

use super::{
    DefaultInstance, DeployStep, Mode, Plan, Process, Project, ProjectPlan, SetupStep,
    http::{Data, Http},
};

const PROJECTS: &str = "dlf dlf-leden conn recall operator conn-radar superheroicons conn-panel-ui orbit-panel launch-ui     mealou hauzer nckrtl ditis-hr fitta house-italy servauto-app servauto-training horizon-new-dawn-website     horizon-new-dawn treadmill-website orbit-website operator-website launch launch-starter-kit platform11 srpm     tankwerk lindaretel circleksinterklaasfeest laravel-toolbar ai-cli-proxy device-catalog sharesafe beast agent mini nick";
const OLD_POOL_ROOT: &str =
    "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-";
#[cfg(target_os = "linux")]
pub(super) const OLD_INCUS_PROJECT: &str = "orbit-instances";
const EXPORT_NODE: &str = "beast";

#[derive(Deserialize)]
struct ProjectSummary {
    id: u64,
    slug: String,
}

#[derive(Deserialize)]
struct Settings {
    #[serde(flatten)]
    project: Project,
    node_id: Option<u64>,
}

#[derive(Deserialize)]
struct Instance {
    id: u64,
    project_id: u64,
    name: String,
    node_id: u64,
    status: String,
    seed_commit: Option<String>,
    checkout_path: Option<String>,
}

#[derive(Deserialize)]
struct Node {
    id: u64,
    name: String,
}

#[derive(Deserialize)]
struct Route {
    project_id: Option<u64>,
    domain: String,
    publication: String,
    targets: Vec<Target>,
    web_root: Option<String>,
    upstream: Option<String>,
}

#[derive(Deserialize)]
struct Target {
    instance_id: u64,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

pub(super) trait Snapshots {
    async fn contains(&self, instance_id: u64, name: &str) -> Result<bool>;
}

/// Read-only snapshot inventory. The export backend has a separate, write-capable boundary.
#[cfg(target_os = "linux")]
pub(super) struct IncusSnapshots(orbit_incus::Local);

#[cfg(target_os = "linux")]
impl IncusSnapshots {
    pub(super) fn at(socket: &str) -> Self {
        Self(orbit_incus::Local::at(socket))
    }
}

#[cfg(target_os = "linux")]
impl Snapshots for IncusSnapshots {
    async fn contains(&self, id: u64, name: &str) -> Result<bool> {
        let incus = self.0.clone();
        let names = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            incus.list_snapshots(OLD_INCUS_PROJECT, &format!("instance-{id}"), deadline)
        })
        .await??;
        Ok(names.iter().any(|snapshot| snapshot == name))
    }
}

pub(super) async fn build(source: &Http, seeds: &impl Snapshots, only: &[String]) -> Result<Plan> {
    let (projects, instances, routes, nodes) = tokio::try_join!(
        source.get::<Data<Vec<ProjectSummary>>>(&["projects"]),
        source.get::<Data<Vec<Instance>>>(&["instances"]),
        source.get::<Data<Vec<Route>>>(&["routes"]),
        source.get::<Data<Vec<Node>>>(&["nodes"]),
    )?;
    let projects: BTreeMap<_, _> = projects
        .data
        .iter()
        .map(|p| (p.slug.as_str(), p.id))
        .collect();
    let nodes: BTreeMap<_, _> = nodes.data.into_iter().map(|n| (n.id, n.name)).collect();
    let mut plan = Plan {
        read_at: Utc::now(),
        projects: Vec::new(),
        missing: Vec::new(),
    };
    let slugs: Vec<_> = if only.is_empty() {
        PROJECTS.split_ascii_whitespace().collect()
    } else {
        only.iter().map(String::as_str).collect()
    };
    for slug in slugs {
        if slug == crate::import::SKIPPED_PROJECT {
            continue;
        }
        let Some(id) = projects.get(slug) else {
            plan.missing.push(slug.to_owned());
            continue;
        };
        let default = instances
            .data
            .iter()
            .find(|i| i.project_id == *id && i.name == "default");
        let routes = routes.data.iter().filter(|r| r.project_id == Some(*id));
        let id = id.to_string();
        let settings_path = ["projects", &id];
        let setup_path = ["projects", &id, "setup-steps"];
        let deploy_path = ["projects", &id, "dev-deploy-steps"];
        let processes_path = ["projects", &id, "process-definitions"];
        let (settings, setup, deploy, names) = tokio::try_join!(
            source.get::<Data<Settings>>(&settings_path),
            source.get::<Data<Vec<SetupStep>>>(&setup_path),
            source.get::<Data<Vec<DeployStep>>>(&deploy_path),
            source.get::<Data<Vec<Name>>>(&processes_path),
        )?;
        let mut project = settings.data.project;
        ensure!(
            project.slug == slug && crate::api::projects::rules::valid_slug(slug),
            "source Project settings have an unexpected slug"
        );
        if project.is_generic() {
            project.node = settings.data.node_id.and_then(|id| nodes.get(&id).cloned());
            project.repository_url = None;
            project.source_access = None;
            project.default_branch = None;
            project.root = None;
        }
        let mut processes = Vec::new();
        for process in names.data {
            let item: Data<Process> = source
                .get(&["projects", &id, "process-definitions", &process.name])
                .await?;
            processes.push(item.data);
        }
        let mut decision = decide(&project, default, &nodes, seeds).await?;
        let gaps = route_gaps(&mut decision, routes);
        let mut entry = ProjectPlan {
            slug: project.slug.clone(),
            project,
            setup_steps: setup.data,
            dev_deploy_steps: deploy.data,
            gaps: project_gaps(gaps, &processes, &decision),
            processes,
            production: None,
            default: decision,
        };
        let redaction_gaps = entry.redaction_gaps()?;
        entry.gaps.extend(redaction_gaps);
        plan.projects.push(entry);
    }
    plan.read_at = Utc::now();
    Ok(plan)
}

const NO_DEFAULT: &str = "the running Orbit has no default Instance";

async fn decide(
    project: &Project,
    default: Option<&Instance>,
    nodes: &BTreeMap<u64, String>,
    snapshots: &impl Snapshots,
) -> Result<DefaultInstance> {
    let (mode, reason, snapshot) = if project.is_generic() {
        (
            Mode::None,
            Some("a generic Project has no Instances".to_owned()),
            None,
        )
    } else if let Some(instance) = default {
        match eligibility(instance, nodes) {
            Ok(snapshot) if snapshots.contains(instance.id, &snapshot).await? => {
                (Mode::Adopt, None, Some(snapshot))
            }
            Ok(_) => (
                Mode::Fresh,
                Some("the default has no seed snapshot".to_owned()),
                None,
            ),
            Err(reason) => (Mode::Fresh, Some(reason), None),
        }
    } else {
        (Mode::Fresh, Some(NO_DEFAULT.to_owned()), None)
    };
    Ok(DefaultInstance {
        mode,
        reason,
        old_instance_id: default.map(|i| i.id),
        snapshot,
        seed_commit: default.and_then(|i| i.seed_commit.clone()),
        domains: Vec::new(),
    })
}

fn eligibility(instance: &Instance, nodes: &BTreeMap<u64, String>) -> Result<String, String> {
    let node = nodes
        .get(&instance.node_id)
        .cloned()
        .unwrap_or_else(|| instance.node_id.to_string());
    if node != EXPORT_NODE {
        return Err(format!("the default runs on {node}, not on {EXPORT_NODE}"));
    }
    let container_root = format!("{OLD_POOL_ROOT}{}/", instance.id);
    if !instance
        .checkout_path
        .as_deref()
        .is_some_and(|path| path.starts_with(&container_root))
    {
        return Err("the default is a host checkout, not a container".to_owned());
    }
    if instance.status != "active" {
        return Err(format!("the default is {}", instance.status));
    }
    instance
        .seed_commit
        .as_deref()
        .filter(|commit| !commit.is_empty())
        .map(|commit| format!("seed-{commit}"))
        .ok_or_else(|| "the default has no seed snapshot".to_owned())
}

fn route_gaps<'a>(
    default: &mut DefaultInstance,
    routes: impl Iterator<Item = &'a Route>,
) -> Vec<String> {
    let mut gaps = Vec::new();
    let mut other_targets = Vec::new();
    for route in routes {
        if route
            .targets
            .iter()
            .any(|t| Some(t.instance_id) == default.old_instance_id)
        {
            if route.web_root.as_deref().unwrap_or_default().is_empty()
                && route.upstream.as_deref().unwrap_or_default().is_empty()
                && route.publication == "private"
            {
                default.domains.push(route.domain.clone());
            } else {
                let root = old_repr(route.web_root.as_deref());
                let upstream = old_repr(route.upstream.as_deref());
                gaps.push(format!(
                    "route {}: web root {root}, upstream {upstream} or a public publication has no Omega form on an Instance Route; left out",
                    route.domain
                ));
            }
        } else {
            let targets = route
                .targets
                .iter()
                .map(|t| t.instance_id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            other_targets.push(format!(
                "route {}: serves Instance {targets}, which is not the default; feature and production Instances do not move",
                route.domain
            ));
        }
    }
    gaps.extend(other_targets);
    gaps
}

fn old_repr(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "None".to_owned();
    };
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            c if c == quote || c == '\\' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c => escaped.push(c),
        }
    }
    format!("{quote}{escaped}{quote}")
}

fn project_gaps(
    mut gaps: Vec<String>,
    processes: &[Process],
    default: &DefaultInstance,
) -> Vec<String> {
    gaps.extend(processes.iter().filter_map(|p| {
        p.development_gap().map(|runtime| {
            format!(
                "process {}: runtime {runtime} cannot run in an Instance container",
                p.name
            )
        })
    }));
    if default.mode == Mode::Fresh && default.old_instance_id.is_none() {
        gaps.push(
            "no default Instance in the running Orbit: the default is created fresh".to_owned(),
        );
    }
    gaps
}

#[cfg(any(test, target_os = "linux"))]
pub(super) fn write(plan: &Plan, path: &Path) -> Result<()> {
    use std::{io::Write, os::unix::fs::PermissionsExt};

    let directory = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(directory).context("open temporary plan")?;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    serde_json::to_writer_pretty(&mut temp, plan)?;
    temp.write_all(b"\n")?;
    temp.persist(path)
        .map_err(|error| error.error)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}
