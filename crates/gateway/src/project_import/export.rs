//! Export a full copy of an existing seed after stripping source-specific devices and services.

use std::{
    fs::File,
    os::unix::fs::DirBuilderExt,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use orbit_incus::{BackupTarget, FileKind, FilePath, Local, SnapshotSource};
use uuid::Uuid;

use super::{Mode, Plan, ProjectPlan, archive_path, plan::OLD_INCUS_PROJECT};

mod archive;

const STAGING_PROJECT: &str = "default";
const STAGING_POOL: &str = "orbit-tasks";
const SYSTEMD: &str = "/etc/systemd/system";
const FILE_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(3600);

pub(super) fn run(plan: &Plan, archives: &Path, only: &[String], socket: &str) -> Result<()> {
    selected(&Local::at(socket), plan, archives, only)
}

struct Staging(String);

impl Staging {
    fn file<'a>(&'a self, path: &'a str) -> Result<FilePath<'a>> {
        Ok(FilePath::new(STAGING_PROJECT, &self.0, path)?)
    }
}

trait Backend {
    fn copy_snapshot(&self, source: &SnapshotSource, staging: &Staging) -> Result<()>;
    fn strip_devices(&self, staging: &Staging) -> Result<()>;
    fn file_names(&self, staging: &Staging, path: &str) -> Result<Vec<String>>;
    fn file_kind(&self, staging: &Staging, path: &str) -> Result<Option<FileKind>>;
    fn remove_file(&self, staging: &Staging, path: &str) -> Result<()>;
    fn export_instance(&self, staging: &Staging, output: &mut File) -> Result<()>;
    fn delete_staging(&self, staging: &Staging) -> Result<()>;
}

impl Backend for Local {
    fn copy_snapshot(&self, source: &SnapshotSource, staging: &Staging) -> Result<()> {
        Ok(self.copy_snapshot_without_profiles(
            source,
            &BackupTarget {
                project: STAGING_PROJECT,
                name: &staging.0,
                pool: STAGING_POOL,
            },
            Instant::now() + OPERATION_TIMEOUT,
        )?)
    }

    fn strip_devices(&self, staging: &Staging) -> Result<()> {
        Ok(self.retain_root_disk(
            STAGING_PROJECT,
            &staging.0,
            Instant::now() + OPERATION_TIMEOUT,
        )?)
    }

    fn file_names(&self, staging: &Staging, path: &str) -> Result<Vec<String>> {
        Ok(self.list_files(staging.file(path)?, Instant::now() + FILE_TIMEOUT)?)
    }

    fn file_kind(&self, staging: &Staging, path: &str) -> Result<Option<FileKind>> {
        Ok(self
            .stat_file(staging.file(path)?, Instant::now() + FILE_TIMEOUT)?
            .map(|info| info.kind))
    }

    fn remove_file(&self, staging: &Staging, path: &str) -> Result<()> {
        self.delete_file(staging.file(path)?, Instant::now() + FILE_TIMEOUT)?;
        Ok(())
    }

    fn export_instance(&self, staging: &Staging, output: &mut File) -> Result<()> {
        Ok(self.export_instance_tar(
            STAGING_PROJECT,
            &staging.0,
            output,
            Instant::now() + OPERATION_TIMEOUT,
        )?)
    }

    fn delete_staging(&self, staging: &Staging) -> Result<()> {
        Ok(self.delete_instance(
            STAGING_PROJECT,
            &staging.0,
            Instant::now() + OPERATION_TIMEOUT,
        )?)
    }
}

fn selected(backend: &impl Backend, plan: &Plan, archives: &Path, only: &[String]) -> Result<()> {
    for project in plan
        .selected(only)
        .filter(|p| p.production.is_none() && p.default.mode == Mode::Adopt)
    {
        ensure!(
            !archives.as_os_str().is_empty(),
            "archive directory is empty"
        );
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(archives)
            .with_context(|| format!("create archive directory {}", archives.display()))?;
        let units = export_one(backend, project, archives)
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

fn export_one(backend: &impl Backend, entry: &ProjectPlan, archives: &Path) -> Result<Vec<String>> {
    let (id, snapshot) = entry.default.seed()?;
    let staging = Staging(format!("orbit-import-{}", Uuid::new_v4().simple()));
    let source = SnapshotSource {
        project: OLD_INCUS_PROJECT.to_owned(),
        instance: format!("instance-{id}"),
        snapshot: snapshot.to_owned(),
    };
    let mut raw = tempfile::tempfile_in(archives).context("open private staging archive")?;
    let export = stage_and_export(backend, &source, &staging, &mut raw);
    let cleanup = backend
        .delete_staging(&staging)
        .context("delete staging container");
    let units = match (export, cleanup) {
        (Ok(units), Ok(())) => units,
        (Err(error), Err(cleanup)) => return Err(error.context(format!("{cleanup:#}"))),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
    };
    let mut backup =
        tempfile::NamedTempFile::new_in(archives).context("open private temporary archive")?;
    archive::write(&mut raw, backup.as_file_mut()).context("pack portable seed archive")?;
    backup.as_file().sync_all()?;
    backup
        .persist(archive_path(archives, &entry.slug))
        .map_err(|error| error.error)?;
    Ok(units)
}

fn stage_and_export(
    backend: &impl Backend,
    source: &SnapshotSource,
    staging: &Staging,
    output: &mut File,
) -> Result<Vec<String>> {
    backend
        .copy_snapshot(source, staging)
        .context("copy source snapshot")?;
    backend
        .strip_devices(staging)
        .context("strip staging devices")?;
    let units = strip_old_units(backend, staging).context("strip old systemd units")?;
    backend
        .export_instance(staging, output)
        .context("export staging container")?;
    Ok(units)
}

fn old_units(entries: &[(String, FileKind)]) -> (Vec<&str>, Vec<&str>) {
    let mut units: Vec<_> = entries
        .iter()
        .filter(|(_, kind)| *kind == FileKind::File)
        .map(|(name, _)| name.as_str())
        .collect();
    units.sort_unstable();
    let mut dropins: Vec<_> = entries
        .iter()
        .filter(|(name, kind)| {
            *kind == FileKind::Directory
                && name
                    .strip_suffix(".d")
                    .is_some_and(|unit| units.binary_search(&unit).is_ok())
        })
        .map(|(name, _)| name.as_str())
        .collect();
    dropins.sort_unstable();
    (units, dropins)
}

fn safe_names(backend: &impl Backend, staging: &Staging, path: &str) -> Result<Vec<String>> {
    let names = backend.file_names(staging, path)?;
    ensure!(
        names.iter().all(|name| {
            !matches!(name.as_str(), "" | "." | "..") && !name.contains(['/', '\0'])
        }),
        "Incus returned an invalid directory entry"
    );
    Ok(names)
}

fn strip_old_units(backend: &impl Backend, staging: &Staging) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    for name in safe_names(backend, staging, SYSTEMD)? {
        if let Some(kind) = backend.file_kind(staging, &format!("{SYSTEMD}/{name}"))? {
            entries.push((name, kind));
        }
    }
    let (units, dropins) = old_units(&entries);
    for dropin in dropins {
        let path = format!("{SYSTEMD}/{dropin}");
        for name in safe_names(backend, staging, &path)? {
            backend.remove_file(staging, &format!("{path}/{name}"))?;
        }
        backend.remove_file(staging, &path)?;
    }
    for (name, _) in entries
        .iter()
        .filter(|(name, kind)| *kind == FileKind::Directory && name.ends_with(".wants"))
    {
        let path = format!("{SYSTEMD}/{name}");
        for name in safe_names(backend, staging, &path)? {
            if units.binary_search(&name.as_str()).is_ok() {
                backend.remove_file(staging, &format!("{path}/{name}"))?;
            }
        }
    }
    for unit in &units {
        backend.remove_file(staging, &format!("{SYSTEMD}/{unit}"))?;
    }
    Ok(units.into_iter().map(str::to_owned).collect())
}

#[cfg(test)]
mod tests;
