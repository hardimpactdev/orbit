//! One-time Project import, driven by a plan file and the two Gateways' HTTP APIs.

mod apply;
mod cli;
mod completion;
#[cfg(target_os = "linux")]
mod export;
pub(crate) mod http;
#[cfg(any(target_os = "linux", test))]
mod plan;
mod production;

#[cfg(test)]
mod tests;

pub(super) use cli::run;

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api::projects::processes::{SpecWrite, redacted_spec_fields};

#[derive(Deserialize, Serialize)]
struct Plan {
    read_at: DateTime<Utc>,
    projects: Vec<ProjectPlan>,
    #[serde(default)]
    missing: Vec<String>,
}

impl Plan {
    fn open(path: &Path) -> Result<Self> {
        let file =
            std::fs::File::open(path).with_context(|| format!("open plan {}", path.display()))?;
        let plan: Self =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|error| {
                anyhow::anyhow!(
                    "invalid plan at line {}, column {}",
                    error.line(),
                    error.column()
                )
            })?;
        for entry in &plan.projects {
            if entry.slug == crate::import::SKIPPED_PROJECT {
                continue;
            }
            ensure!(
                crate::api::projects::rules::valid_slug(&entry.slug)
                    && entry.slug == entry.project.slug,
                "invalid or mismatched Project slug in plan"
            );
            ensure!(
                (entry.default.mode == Mode::None) == entry.project.is_generic(),
                "invalid default mode for {}",
                entry.slug
            );
            if entry.default.mode == Mode::Adopt {
                entry.default.seed()?;
            }
            if let Some(production) = &entry.production {
                ensure!(
                    !entry.project.is_generic(),
                    "production settings require a repository Project"
                );
                production.validate()?;
            }
        }
        Ok(plan)
    }

    fn selected<'a>(&'a self, only: &'a [String]) -> impl Iterator<Item = &'a ProjectPlan> {
        self.projects
            .iter()
            .filter(|p| p.slug != crate::import::SKIPPED_PROJECT)
            .filter(|p| only.is_empty() || only.contains(&p.slug))
    }
}

#[derive(Deserialize, Serialize)]
struct ProjectPlan {
    slug: String,
    project: Project,
    setup_steps: Vec<SetupStep>,
    dev_deploy_steps: Vec<DeployStep>,
    processes: Vec<Process>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    production: Option<production::Settings>,
    default: DefaultInstance,
    gaps: Vec<String>,
}

impl ProjectPlan {
    fn redaction_gaps(&self) -> Result<Vec<String>> {
        let mut gaps = Vec::new();
        for process in self
            .processes
            .iter()
            .filter(|process| self.production.is_none() || process.is_production())
        {
            let spec = serde_json::to_value(&process.spec).context("encode process spec")?;
            gaps.extend(
                redacted_spec_fields(&spec, SpecWrite::Create)
                    .into_iter()
                    .map(|field| format!("process {}: source redacted {field}", process.name)),
            );
        }
        Ok(gaps)
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Project {
    slug: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_access: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    node: Option<String>,
}

impl Project {
    fn is_generic(&self) -> bool {
        self.kind == "generic"
    }
}

#[derive(Deserialize, Serialize)]
struct SetupStep {
    name: String,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct DeployStep {
    name: String,
    command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
struct Process {
    name: String,
    environments: Vec<String>,
    spec: ProcessSpec,
}

impl Process {
    fn is_production(&self) -> bool {
        self.environments
            .iter()
            .any(|env| env == crate::db::instances::kind::PRODUCTION)
    }

    fn development_gap(&self) -> Option<&str> {
        (self.spec.runtime.as_deref() != Some("systemd")
            && self.environments.iter().any(|e| e == "development"))
        .then(|| self.spec.runtime.as_deref().unwrap_or("None"))
    }
}

#[derive(Deserialize, Serialize)]
struct ProcessSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ports: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    volumes: Option<Vec<Volume>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_alive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restart_on_deploy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    health_check: Option<orbit_proto::HealthCheck>,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_mount_paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    preset_version: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct Volume {
    source: String,
    target: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only: Option<bool>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Adopt,
    Fresh,
    None,
}

#[derive(Deserialize, Serialize)]
struct DefaultInstance {
    mode: Mode,
    reason: Option<String>,
    old_instance_id: Option<u64>,
    snapshot: Option<String>,
    seed_commit: Option<String>,
    domains: Vec<String>,
}

impl DefaultInstance {
    fn seed(&self) -> Result<(u64, &str)> {
        let id = self
            .old_instance_id
            .filter(|id| *id != 0)
            .context("adopted default needs an Instance ID")?;
        let snapshot = self
            .snapshot
            .as_deref()
            .context("adopted default needs a snapshot")?;
        ensure!(
            snapshot
                .strip_prefix("seed-")
                .is_some_and(|commit| !commit.is_empty()
                    && commit.bytes().all(|c| c.is_ascii_hexdigit())
                    && self.seed_commit.as_deref() == Some(commit)),
            "invalid snapshot for Instance {id}"
        );
        Ok((id, snapshot))
    }
}

fn archive_path(directory: &Path, slug: &str) -> std::path::PathBuf {
    directory.join(format!("{slug}.tar.zst"))
}
