//! Export a full copy of an existing seed after stripping source-specific devices and services.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "wire the workflow when orbit-incus exposes typed snapshot copy and backup APIs"
    )
)]

use std::{os::unix::fs::DirBuilderExt, path::Path};

use anyhow::{Context, Result, bail, ensure};
use uuid::Uuid;

use super::{Mode, Plan, ProjectPlan, archive_path, plan::OLD_INCUS_PROJECT};

const STAGING_PROJECT: &str = "default";
const STAGING_POOL: &str = "orbit-tasks";
const SYSTEMD: &str = "/etc/systemd/system";

pub(super) fn run(plan: &Plan, archives: &Path, only: &[String]) -> Result<()> {
    if plan.selected(only).any(|p| p.default.mode == Mode::Adopt) {
        ensure!(
            !archives.as_os_str().is_empty(),
            "archive directory is empty"
        );
        bail!("seed export requires typed snapshot copy, file and backup support from orbit-incus");
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct InstanceRef<'a> {
    project: &'a str,
    name: &'a str,
}

#[derive(Debug)]
struct SnapshotCopy<'a> {
    source: InstanceRef<'a>,
    snapshot: &'a str,
    staging: InstanceRef<'a>,
    pool: &'a str,
    profiles: Profiles,
}

#[derive(Debug, PartialEq, Eq)]
enum Profiles {
    None,
}

#[derive(Debug, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug)]
struct Entry {
    name: String,
    kind: EntryKind,
}

trait Backend {
    /// Copy an existing snapshot into a stopped staging container in another storage pool.
    async fn copy_snapshot(&self, copy: &SnapshotCopy<'_>) -> Result<()>;
    async fn devices(&self, staging: &InstanceRef<'_>) -> Result<Vec<String>>;
    async fn remove_device(&self, staging: &InstanceRef<'_>, device: &str) -> Result<()>;
    async fn entries(&self, staging: &InstanceRef<'_>, path: &str) -> Result<Vec<Entry>>;
    async fn remove_file(&self, staging: &InstanceRef<'_>, path: &str) -> Result<()>;
    /// Write a zstd-compressed, instance-only backup to an already private file.
    async fn export_instance(
        &self,
        staging: &InstanceRef<'_>,
        output: &mut tokio::fs::File,
    ) -> Result<()>;
    /// Delete staging, including after a partially completed copy. Treat absence as success.
    async fn delete_staging(&self, staging: &InstanceRef<'_>) -> Result<()>;
}

async fn selected(
    backend: &impl Backend,
    plan: &Plan,
    archives: &Path,
    only: &[String],
) -> Result<()> {
    for project in plan
        .selected(only)
        .filter(|p| p.default.mode == Mode::Adopt)
    {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(archives)
            .with_context(|| format!("create archive directory {}", archives.display()))?;
        let units = export_one(backend, project, archives)
            .await
            .with_context(|| format!("export {}", project.slug))?;
        println!(
            "{}: exported {} (removed {} units)",
            project.slug,
            archive_path(archives, &project.slug).display(),
            units.len()
        );
    }
    Ok(())
}

async fn export_one(
    backend: &impl Backend,
    entry: &ProjectPlan,
    archives: &Path,
) -> Result<Vec<String>> {
    let (id, snapshot) = entry.default.seed()?;
    let staging = format!("orbit-import-{}", Uuid::new_v4().simple());
    let source = format!("instance-{id}");
    let copy = SnapshotCopy {
        source: InstanceRef {
            project: OLD_INCUS_PROJECT,
            name: &source,
        },
        snapshot,
        staging: InstanceRef {
            project: STAGING_PROJECT,
            name: &staging,
        },
        pool: STAGING_POOL,
        profiles: Profiles::None,
    };
    let backup =
        tempfile::NamedTempFile::new_in(archives).context("open private temporary archive")?;
    let mut output = tokio::fs::File::from_std(backup.reopen()?);
    let export = stage_and_export(backend, &copy, &mut output).await;
    let cleanup = backend
        .delete_staging(&copy.staging)
        .await
        .context("delete staging container");
    let units = match (export, cleanup) {
        (Ok(units), Ok(())) => units,
        (Err(error), Err(cleanup)) => return Err(error.context(format!("{cleanup:#}"))),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
    };
    output.sync_all().await?;
    ensure!(
        output.metadata().await?.len() > 0,
        "Incus exported an empty archive"
    );
    backup
        .persist(archive_path(archives, &entry.slug))
        .map_err(|error| error.error)?;
    Ok(units)
}

async fn stage_and_export(
    backend: &impl Backend,
    copy: &SnapshotCopy<'_>,
    output: &mut tokio::fs::File,
) -> Result<Vec<String>> {
    backend
        .copy_snapshot(copy)
        .await
        .context("copy source snapshot")?;
    for device in backend.devices(&copy.staging).await? {
        if device != "root" {
            backend.remove_device(&copy.staging, &device).await?;
        }
    }
    let units = strip_old_units(backend, &copy.staging).await?;
    backend
        .export_instance(&copy.staging, output)
        .await
        .context("export staging container")?;
    Ok(units)
}

fn old_units(entries: &[Entry]) -> (Vec<&str>, Vec<&str>) {
    let mut units: Vec<_> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .map(|e| e.name.as_str())
        .collect();
    units.sort_unstable();
    let mut dropins: Vec<_> = entries
        .iter()
        .filter(|e| {
            e.kind == EntryKind::Directory
                && e.name
                    .strip_suffix(".d")
                    .is_some_and(|unit| units.binary_search(&unit).is_ok())
        })
        .map(|e| e.name.as_str())
        .collect();
    dropins.sort_unstable();
    (units, dropins)
}

async fn safe_entries(
    backend: &impl Backend,
    staging: &InstanceRef<'_>,
    path: &str,
) -> Result<Vec<Entry>> {
    let entries = backend.entries(staging, path).await?;
    ensure!(
        entries.iter().all(|e| {
            !matches!(e.name.as_str(), "" | "." | "..") && !e.name.contains(['/', '\0'])
        }),
        "Incus returned an invalid directory entry"
    );
    Ok(entries)
}

async fn strip_old_units(backend: &impl Backend, staging: &InstanceRef<'_>) -> Result<Vec<String>> {
    let entries = safe_entries(backend, staging, SYSTEMD).await?;
    let (units, dropins) = old_units(&entries);
    for dropin in dropins {
        let path = format!("{SYSTEMD}/{dropin}");
        for entry in safe_entries(backend, staging, &path).await? {
            backend
                .remove_file(staging, &format!("{path}/{}", entry.name))
                .await?;
        }
        backend.remove_file(staging, &path).await?;
    }
    for wants in entries
        .iter()
        .filter(|e| e.kind == EntryKind::Directory && e.name.ends_with(".wants"))
    {
        let path = format!("{SYSTEMD}/{}", wants.name);
        for link in safe_entries(backend, staging, &path).await? {
            if units.binary_search(&link.name.as_str()).is_ok() {
                backend
                    .remove_file(staging, &format!("{path}/{}", link.name))
                    .await?;
            }
        }
    }
    for unit in &units {
        backend
            .remove_file(staging, &format!("{SYSTEMD}/{unit}"))
            .await?;
    }
    Ok(units.into_iter().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests;
