//! Apply the plan through Gateway HTTP, preserving records that already exist by name.

use std::{collections::BTreeSet, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Body, Method, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::db::instances::{DEFAULT, status};

use super::{
    DeployStep, Mode, Plan, Process, ProjectPlan, SetupStep, archive_path, completion,
    http::{self, Data, Http},
    production,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyMode {
    Dry,
    Records,
    Real,
}

pub(super) struct Options<'a> {
    pub(super) mode: ApplyMode,
    pub(super) only: &'a [String],
    pub(super) archives: &'a Path,
    pub(super) node: &'a str,
    pub(super) suffix: &'a str,
}

pub(super) async fn run(gateway: &Http, plan: &Plan, options: Options<'_>) -> Result<()> {
    if plan.selected(options.only).any(|p| p.production.is_none()) {
        ensure!(
            !options.node.is_empty(),
            "a development import needs --node"
        );
        ensure!(
            crate::api::valid_domain_suffix(options.suffix),
            "a development import needs a valid --domain-suffix"
        );
    }
    let mut failed = Vec::new();
    let mut selected = 0;
    for entry in plan.selected(options.only) {
        selected += 1;
        if let Err(error) = apply_project(gateway, entry, &options).await {
            eprintln!("{}: {error:#}", entry.slug);
            failed.push(entry.slug.as_str());
        }
    }
    if !plan.missing.is_empty() {
        println!("missing in the running Orbit: {}", plan.missing.join(", "));
    }
    println!(
        "{}: {selected} Projects, {} failed",
        if options.mode == ApplyMode::Dry {
            "dry run"
        } else {
            "apply"
        },
        failed.len()
    );
    if !failed.is_empty() {
        bail!("failed Projects: {}", failed.join(", "));
    }
    Ok(())
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Instance {
    id: i64,
    name: String,
    status: String,
}

#[derive(Default, Deserialize)]
struct PageMeta {
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct List<T> {
    data: Vec<T>,
    #[serde(default)]
    meta: PageMeta,
}

pub(super) async fn list<T: DeserializeOwned>(
    gateway: &Http,
    path: &[&str],
    query: &[(&str, &str)],
) -> Result<Vec<T>> {
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();
    let mut cursor = None::<String>;
    loop {
        let mut request = gateway.request(Method::GET, path).query(query);
        if let Some(cursor) = &cursor {
            request = request.query(&[("cursor", cursor)]);
        }
        let response = http::send(request, path).await?;
        let page: List<T> = http::decode(response, StatusCode::OK, path).await?;
        items.extend(page.data);
        let Some(next) = page.meta.next_cursor else {
            return Ok(items);
        };
        ensure!(
            seen.insert(next.clone()),
            "Gateway repeated a pagination cursor"
        );
        cursor = Some(next);
    }
}

async fn exists(gateway: &Http, path: &[&str]) -> Result<bool> {
    let response = http::send(gateway.request(Method::GET, path), path).await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(false);
    }
    http::check(&response, &[StatusCode::OK], path)?;
    Ok(true)
}

pub(super) async fn create_record(
    gateway: &Http,
    path: &[&str],
    body: &impl Serialize,
) -> Result<()> {
    let response = http::send(gateway.request(Method::POST, path).json(body), path).await?;
    http::check(&response, &[StatusCode::OK, StatusCode::CREATED], path)
}

async fn add_records<'a, T: Serialize + 'a>(
    gateway: &Http,
    path: &[&str],
    records: impl IntoIterator<Item = &'a T>,
    name: impl Fn(&T) -> &str,
) -> Result<()> {
    let mut have: BTreeSet<String> = list::<Name>(gateway, path, &[])
        .await?
        .into_iter()
        .map(|item| item.name)
        .collect();
    for record in records {
        if have.insert(name(record).to_owned()) {
            create_record(gateway, path, record).await?;
        }
    }
    Ok(())
}

pub(super) fn map_domain(domain: &str, suffix: &str) -> Option<String> {
    let (head, _) = domain.rsplit_once('.')?;
    (!head.is_empty()).then(|| format!("{head}.{suffix}"))
}

fn domain(entry: &ProjectPlan, suffix: &str) -> Option<String> {
    entry
        .default
        .domains
        .first()
        .and_then(|d| map_domain(d, suffix))
}

pub(super) fn describe(entry: &ProjectPlan, suffix: &str, node: &str) -> Result<String> {
    if let Some(production) = &entry.production {
        return Ok(production.describe(entry));
    }
    let default = &entry.default;
    let reason = default.reason.as_deref().unwrap_or_default();
    let decision = match default.mode {
        Mode::Adopt => {
            let (id, snapshot) = default.seed()?;
            format!("default on {node} ADOPTED from instance-{id}/{snapshot}")
        }
        Mode::Fresh => format!("default on {node} FRESH ({reason})"),
        Mode::None => format!("no Instance ({reason})"),
    };
    let mut line = format!(
        "create {} Project; {} setup steps; {} dev deploy steps; {} Project processes; {decision}",
        entry.project.kind,
        entry.setup_steps.len(),
        entry.dev_deploy_steps.len(),
        entry.processes.len()
    );
    if let Some(domain) = domain(entry, suffix) {
        line.push_str(&format!("; Route {domain}"));
    }
    Ok(line)
}

async fn apply_project(gateway: &Http, entry: &ProjectPlan, options: &Options<'_>) -> Result<()> {
    let slug = entry.slug.as_str();
    if options.mode != ApplyMode::Dry {
        let gaps = entry.redaction_gaps()?;
        ensure!(
            gaps.is_empty(),
            "replace redacted process values in the plan before apply ({})",
            gaps.join(", ")
        );
    }
    let mut project = entry.project.clone();
    let node_gap = if let Some(node) = &project.node
        && !exists(gateway, &["nodes", node]).await?
    {
        let gap = format!(
            "node {node} is not an Omega node yet: the generic Project is created without it"
        );
        project.node = None;
        Some(gap)
    } else {
        None
    };
    if options.mode == ApplyMode::Dry {
        let state = if exists(gateway, &["projects", slug]).await? {
            "exists"
        } else {
            "new"
        };
        println!(
            "[dry] {slug} ({state}): {}",
            describe(entry, options.suffix, options.node)?
        );
        for gap in entry.gaps.iter().chain(node_gap.iter()) {
            println!("[dry]   gap: {gap}");
        }
        return Ok(());
    }

    let target = match (&entry.production, options.mode) {
        (Some(settings), ApplyMode::Real) => Some(settings.target(gateway, slug).await?),
        _ => None,
    };
    for gap in entry.gaps.iter().chain(node_gap.iter()) {
        println!("{slug}: gap: {gap}");
    }
    create_record(gateway, &["projects"], &project).await?;
    if let Some(settings) = &entry.production {
        production::apply(gateway, entry, settings, target).await?;
        println!("{slug}: production settings recorded");
        return Ok(());
    }
    add_records(
        gateway,
        &["projects", slug, "setup-steps"],
        &entry.setup_steps,
        |step: &SetupStep| &step.name,
    )
    .await?;
    add_records(
        gateway,
        &["projects", slug, "dev-deploy-steps"],
        &entry.dev_deploy_steps,
        |step: &DeployStep| &step.name,
    )
    .await?;
    let processes = entry
        .processes
        .iter()
        .filter(|p| p.development_gap().is_none());
    add_records(
        gateway,
        &["projects", slug, "processes"],
        processes,
        |p: &Process| &p.name,
    )
    .await?;

    if entry.default.mode == Mode::None || options.mode == ApplyMode::Records {
        println!("{slug}: Project, steps and processes recorded");
        return Ok(());
    }
    let instances: Vec<Instance> = list(gateway, &["instances"], &[("project", slug)]).await?;
    if let Some(default) = instances.iter().find(|instance| instance.name == DEFAULT) {
        ensure!(
            default.status == status::ACTIVE,
            "existing default Instance {} is {}",
            default.id,
            default.status
        );
        println!("{slug}: default exists");
        return Ok(());
    }

    let seed_archive = if entry.default.mode == Mode::Adopt {
        Some(upload(gateway, &archive_path(options.archives, slug)).await?)
    } else {
        None
    };
    let body = CreateInstance {
        project: slug,
        node: options.node,
        name: DEFAULT,
        domain: domain(entry, options.suffix),
        seed_archive,
    };
    let path = &["instances"];
    let response = http::send(gateway.request(Method::POST, path).json(&body), path).await?;
    let operation: Data<Operation> = http::decode(response, StatusCode::ACCEPTED, path).await?;
    let done = completion::follow(gateway, operation.data).await?;
    let result = done.result.unwrap_or_default();
    println!(
        "{slug}: default on {}, container {}, seed {}",
        options.node,
        result.container.as_deref().unwrap_or("-"),
        result.seed.as_deref().unwrap_or("-")
    );
    Ok(())
}

#[derive(Serialize)]
struct CreateInstance<'a> {
    project: &'a str,
    node: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seed_archive: Option<SeedArchive>,
}

#[derive(Deserialize, Serialize)]
struct SeedArchive {
    name: String,
    sha256: String,
    bytes: u64,
}

async fn upload(gateway: &Http, archive: &Path) -> Result<SeedArchive> {
    let file = tokio::fs::File::open(archive)
        .await
        .with_context(|| format!("open seed archive {}", archive.display()))?;
    let metadata = file.metadata().await?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "seed archive must be a nonempty file"
    );
    let path = &["seed-archives"];
    let request = gateway
        .request(Method::POST, path)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .header(reqwest::header::CONTENT_LENGTH, metadata.len())
        .timeout(Duration::from_secs(3600))
        .body(Body::wrap_stream(ReaderStream::new(file)));
    let response = http::send(request, path).await?;
    let uploaded: Data<SeedArchive> = http::decode(response, StatusCode::CREATED, path).await?;
    ensure!(
        uploaded.data.bytes == metadata.len(),
        "Gateway stored a different seed archive size"
    );
    Ok(uploaded.data)
}

#[derive(Deserialize)]
pub(super) struct Operation {
    pub(super) id: Uuid,
    pub(super) status: OperationStatus,
    result: Option<InstanceResult>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum OperationStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
}

impl OperationStatus {
    pub(super) fn terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

#[derive(Default, Deserialize)]
struct InstanceResult {
    container: Option<String>,
    seed: Option<String>,
}
