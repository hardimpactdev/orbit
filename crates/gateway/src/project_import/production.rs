//! Production settings from a reviewed plan, applied to a cloned Instance before its first release.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};

use crate::{
    db::{instances, instances::kind::PRODUCTION, steps::phase},
    operations::environment,
};

use super::{
    ProjectPlan,
    apply::{create_record, list},
    http::{self, Data, Http},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    instance: String,
    node: String,
    branch: String,
    shared_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    never_sleep: Option<bool>,
    #[serde(default)]
    deploy_steps: Vec<Step>,
    #[serde(default)]
    schedules: Vec<Schedule>,
    #[serde(default)]
    node_services: Vec<Service>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    name: String,
    phase: String,
    command: String,
    timeout_seconds: i64,
    required: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Schedule {
    name: String,
    environments: Vec<String>,
    spec: ScheduleSpec,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ScheduleSpec {
    command: String,
    calendar: String,
    timeout_seconds: i64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Service {
    node: String,
    process: String,
    port: u16,
    host_env_key: String,
    port_env_key: String,
}

#[derive(Deserialize)]
pub(super) struct Target {
    id: i64,
    name: String,
    kind: String,
    status: String,
    deployment_branch: Option<String>,
    shared_paths: Option<Vec<String>>,
    release: Option<Release>,
    container: Option<String>,
    auto_deploy: Option<AutoDeploy>,
}

#[derive(Deserialize)]
struct Release {
    live: Option<String>,
    old: Option<String>,
}

#[derive(Deserialize)]
struct AutoDeploy {
    enabled: bool,
}

#[derive(Deserialize)]
struct InstanceSchedule {
    name: String,
    project_schedule_id: Option<String>,
}

impl Settings {
    pub(super) async fn import_environment(
        &self,
        slug: &str,
        file: &std::path::Path,
    ) -> laravel::Result<usize> {
        crate::import::production_environment(slug, &self.instance, &self.node, file).await
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            crate::api::projects::rules::valid_slug(&self.instance)
                && self.instance != instances::DEFAULT
                && crate::api::projects::rules::valid_slug(&self.node)
                && orbit_proto::is_valid_branch(&self.branch),
            "invalid production Instance, node or branch in plan"
        );
        let mut step_names = BTreeSet::new();
        for step in &self.deploy_steps {
            ensure!(
                matches!(step.phase.as_str(), phase::BEFORE | phase::AFTER)
                    && step_names.insert(&step.name),
                "invalid production deploy phase or duplicate step in plan"
            );
            ensure!(
                step.command != crate::api::projects::processes::REDACTED,
                "replace the redacted production deploy step command before import"
            );
        }
        let mut schedule_names = BTreeSet::new();
        for schedule in &self.schedules {
            ensure!(
                schedule.environments.iter().any(|env| env == PRODUCTION)
                    && schedule_names.insert(&schedule.name),
                "production schedules must name production and have distinct names"
            );
            ensure!(
                schedule.spec.command != crate::api::projects::processes::REDACTED,
                "replace the redacted production Schedule command before import"
            );
        }
        let mut env_keys = BTreeSet::new();
        for service in &self.node_services {
            ensure!(
                !service.node.is_empty()
                    && !service.process.is_empty()
                    && service.port != 0
                    && [&service.host_env_key, &service.port_env_key]
                        .into_iter()
                        .all(|key| environment::valid_key(key) && env_keys.insert(key)),
                "invalid production Node service or conflicting environment keys"
            );
        }
        Ok(())
    }

    pub(super) fn describe(&self, entry: &ProjectPlan) -> String {
        let processes = entry.processes.iter().filter(|p| p.is_production()).count();
        format!(
            "production Instance {} on {}, branch {}; {} deploy steps; {processes} Project processes; {} Project schedules; {} Node services",
            self.instance,
            self.node,
            self.branch,
            self.deploy_steps.len(),
            self.schedules.len(),
            self.node_services.len()
        )
    }

    pub(super) async fn target(&self, gateway: &Http, slug: &str) -> Result<Target> {
        let targets: Vec<Target> = list(
            gateway,
            &["instances"],
            &[("project", slug), ("node", &self.node)],
        )
        .await?;
        let target = targets
            .into_iter()
            .find(|target| {
                target.name == self.instance && target.kind == instances::kind::PRODUCTION
            })
            .with_context(|| {
                format!(
                    "clone production Instance {} on {} first",
                    self.instance, self.node
                )
            })?;
        ensure!(
            target.status == instances::status::ACTIVE
                && target.container.is_none()
                && target
                    .release
                    .as_ref()
                    .is_some_and(|r| r.live.is_none() && r.old.is_none())
                && target.auto_deploy.as_ref().is_some_and(|a| !a.enabled),
            "production import requires an active clone before its first release with auto-deploy disabled"
        );
        if !self.schedules.is_empty() {
            let id = target.id.to_string();
            let copies: Vec<InstanceSchedule> = list(
                gateway,
                &["schedules"],
                &[("target_type", "instance"), ("target_id", &id)],
            )
            .await?;
            ensure!(
                self.schedules.iter().all(|schedule| copies
                    .iter()
                    .any(|copy| copy.name == schedule.name && copy.project_schedule_id.is_some())),
                "import the Project schedules with --records-only before cloning the production Instance"
            );
        }
        Ok(target)
    }
}

pub(super) async fn apply(
    gateway: &Http,
    entry: &ProjectPlan,
    settings: &Settings,
    target: Option<Target>,
) -> Result<()> {
    let slug = entry.slug.as_str();
    add_definitions(
        gateway,
        &["projects", slug, "processes"],
        entry.processes.iter().filter(|p| p.is_production()),
        |p| &p.name,
    )
    .await?;
    add_definitions(
        gateway,
        &["projects", slug, "schedules"],
        &settings.schedules,
        |s| &s.name,
    )
    .await?;
    let Some(target) = target else {
        return Ok(());
    };
    let id = target.id.to_string();
    // The Instance view exposes effective sleep behavior. Set an explicit policy even when a
    // Node service currently makes the effective value match it.
    let settings_changed = target.deployment_branch.as_deref() != Some(&settings.branch)
        || target.shared_paths.as_ref() != Some(&settings.shared_paths)
        || settings.never_sleep.is_some();
    if settings_changed {
        #[derive(Serialize)]
        struct Patch<'a> {
            branch: &'a str,
            shared_paths: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            never_sleep: Option<bool>,
        }
        let path = &["instances", &id];
        let body = Patch {
            branch: &settings.branch,
            shared_paths: &settings.shared_paths,
            never_sleep: settings.never_sleep,
        };
        let response = http::send(gateway.request(Method::PATCH, path).json(&body), path).await?;
        http::check(&response, &[StatusCode::OK], path)?;
    }
    add_services(gateway, &id, &settings.node_services).await?;
    add_steps(gateway, &id, &settings.deploy_steps).await
}

#[derive(Deserialize)]
struct Definition {
    name: String,
    environments: Vec<String>,
}

async fn add_definitions<'a, T: Serialize + 'a>(
    gateway: &Http,
    path: &[&str],
    records: impl IntoIterator<Item = &'a T>,
    name: impl Fn(&T) -> &str,
) -> Result<()> {
    let mut records = records.into_iter().peekable();
    if records.peek().is_none() {
        return Ok(());
    }
    let present: Vec<Definition> = list(gateway, path, &[]).await?;
    for record in records {
        let name = name(record);
        if let Some(existing) = present.iter().find(|row| row.name == name) {
            ensure!(
                existing.environments.iter().any(|env| env == PRODUCTION),
                "existing definition {name} has no production environment"
            );
        } else {
            create_record(gateway, path, record).await?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct StepName {
    name: String,
    phase: String,
}

async fn add_steps(gateway: &Http, id: &str, steps: &[Step]) -> Result<()> {
    if steps.is_empty() {
        return Ok(());
    }
    let path = &["instances", id, "deploy-steps"];
    let existing: Vec<StepName> = list(gateway, path, &[]).await?;
    let names: BTreeMap<_, _> = existing
        .iter()
        .enumerate()
        .map(|(position, s)| (s.name.as_str(), (s.phase.as_str(), position)))
        .collect();
    let mut previous = BTreeMap::new();
    for step in steps {
        if let Some(&(phase, position)) = names.get(step.name.as_str()) {
            ensure!(
                phase == step.phase,
                "an existing production deploy step uses a different phase"
            );
            ensure!(
                previous
                    .insert(phase, position)
                    .is_none_or(|last| last < position),
                "existing production deploy steps are in a different order"
            );
        }
    }
    for (i, step) in steps.iter().enumerate() {
        if names.contains_key(step.name.as_str()) {
            continue;
        }
        let before = steps[i + 1..]
            .iter()
            .find(|next| next.phase == step.phase && names.contains_key(next.name.as_str()));
        #[derive(Serialize)]
        struct Create<'a> {
            #[serde(flatten)]
            step: &'a Step,
            #[serde(skip_serializing_if = "Option::is_none")]
            before: Option<&'a str>,
        }
        create_record(
            gateway,
            path,
            &Create {
                step,
                before: before.map(|next| next.name.as_str()),
            },
        )
        .await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct NodeProcess {
    id: i64,
    name: String,
    runtime: String,
    instance_id: Option<i64>,
}

#[derive(Serialize)]
struct Attachment<'a> {
    process_id: i64,
    port: u16,
    host_env_key: &'a str,
    port_env_key: &'a str,
}

#[derive(Deserialize)]
struct ExistingAttachment {
    process_id: i64,
    port: u16,
    host_env_key: String,
    port_env_key: String,
}

async fn add_services(gateway: &Http, id: &str, services: &[Service]) -> Result<()> {
    if services.is_empty() {
        return Ok(());
    }
    let path = &["instances", id, "node-service-targets"];
    let Data { data: existing }: Data<Vec<ExistingAttachment>> = gateway.get(path).await?;
    let mut pending = Vec::new();
    for service in services {
        let processes: Vec<NodeProcess> = list(
            gateway,
            &["processes"],
            &[("target_type", "node"), ("target_id", &service.node)],
        )
        .await?;
        let process = processes
            .iter()
            .find(|p| p.name == service.process && p.runtime == "docker" && p.instance_id.is_none())
            .with_context(|| {
                format!(
                    "Node Process {} on {} is missing",
                    service.process, service.node
                )
            })?;
        if existing.iter().any(|row| {
            row.process_id == process.id
                && row.port == service.port
                && row.host_env_key == service.host_env_key
                && row.port_env_key == service.port_env_key
        }) {
            continue;
        }
        pending.push(Attachment {
            process_id: process.id,
            port: service.port,
            host_env_key: &service.host_env_key,
            port_env_key: &service.port_env_key,
        });
    }
    for attachment in &pending {
        create_record(gateway, path, attachment).await?;
    }
    Ok(())
}
