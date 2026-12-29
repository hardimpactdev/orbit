//! Offline import of legacy Project Documents that already live in private S3 storage.

mod source;

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Parser, error::ErrorKind};
use laravel::{
    container,
    db::{Connection, Query, Row},
};
use orbit_extension::Refusal;
use serde::Serialize;

use crate::{documents, s3::ClientService, storage::Config};
use source::{Destination, Entry, Snapshot, Version};

#[derive(Parser)]
#[command(name = "orbit-hub import-documents", disable_version_flag = true)]
/// Verify and import Project Documents from an Orbit SQLite snapshot and its Documents inventory report.
#[command(
    long_about = "Verify the Orbit SQLite snapshot against the private report produced by project-documents:cleanup:reconcile, then import into the existing ORBIT_DB (default orbit.db). Configure Documents storage for the same S3 destination first and supply its APP_KEY. Projects are matched by slug and version authors by node name."
)]
struct Args {
    /// Path to a consistent SQLite snapshot of the old Orbit Hub.
    #[arg(long, value_name = "PATH")]
    source_db: PathBuf,
    /// Path to Orbit's complete orbit-document-inventory-v1 JSON report.
    #[arg(long, value_name = "PATH")]
    manifest: PathBuf,
    /// Verify counts, objects and destination conflicts without writing rows or rebuilding search.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    DryRun,
    Apply,
}

#[derive(Serialize)]
struct Report {
    dry_run: bool,
    entries: Counts,
    versions: Counts,
    verified_objects: usize,
}

#[derive(Serialize)]
struct Counts {
    source: usize,
    skipped: usize,
    existing: usize,
    new: usize,
}

impl Counts {
    fn new(retained: usize, skipped: usize, existing: usize) -> Self {
        Self {
            source: retained + skipped,
            skipped,
            existing,
            new: retained - existing,
        }
    }
}

pub(super) async fn run(db: Connection, args: Vec<OsString>) -> laravel::Result<String> {
    async {
        let args =
            match Args::try_parse_from(std::iter::once("import-documents".into()).chain(args)) {
                Ok(args) => args,
                Err(error) if error.kind() == ErrorKind::DisplayHelp => {
                    return Ok(error.to_string());
                }
                Err(error) => return Err(error.into()),
            };
        let snapshot = Snapshot::read(&args.source_db, &args.manifest)?;
        let mode = if args.dry_run {
            Mode::DryRun
        } else {
            Mode::Apply
        };
        let client = container::resolve::<ClientService>()
            .await
            .map_err(database_error)?;
        let report = import(&db, &client.0, snapshot, mode).await?;
        Ok(format!("{}\n", serde_json::to_string(&report)?))
    }
    .await
    .map_err(|error: anyhow::Error| laravel::Error::msg(format!("{error:#}")))
}

async fn import(
    db: &Connection,
    http: &reqwest::Client,
    snapshot: Snapshot,
    mode: Mode,
) -> Result<Report> {
    let config = destination_config(db, &snapshot.destination).await?;
    let s3 = config.s3(http);
    let current = snapshot
        .entries
        .iter()
        .filter_map(|(entry, _)| entry.current_version_id)
        .collect::<HashSet<_>>();
    let mut bodies = HashMap::new();
    for version in &snapshot.versions {
        let body = documents::verified_object(
            &s3,
            &version.storage_key,
            usize::try_from(version.size_bytes)?,
            &version.sha256,
        )
        .await
        .with_context(|| {
            format!(
                "verify size and SHA-256 for Orbit document version {}",
                version.id
            )
        })?;
        if mode == Mode::Apply
            && current.contains(&version.id)
            && let Some(text) = documents::searchable_text(&body, &version.media_type)
        {
            bodies.insert(version.id, text.to_owned());
        }
    }
    // All S3 I/O is complete. Recheck the destination and resolve identities inside SQLite's snapshot.
    orbit_extension::transaction(import_failed, async {
        apply(db, &snapshot, &bodies, mode)
            .await
            .map_err(import_failed)
    })
    .await
    .map_err(|refusal| anyhow::anyhow!(refusal.message))
}

fn import_failed(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(500, "project_documents.import_failed", format!("{error:#}"))
}

fn database_error(error: laravel::Error) -> anyhow::Error {
    anyhow::Error::from_boxed(error.into())
}

async fn destination_config(db: &Connection, destination: &Destination) -> Result<Config> {
    let config = Config::load(db)
        .await
        .context("load destination document storage")?;
    ensure!(
        config.points_to(
            &destination.endpoint,
            &destination.region,
            &destination.bucket
        ),
        "destination document storage differs from the Orbit inventory report"
    );
    Ok(config)
}

async fn apply(
    db: &Connection,
    snapshot: &Snapshot,
    bodies: &HashMap<i64, String>,
    mode: Mode,
) -> Result<Report> {
    destination_config(db, &snapshot.destination).await?;
    let mut projects = HashMap::new();
    let mut existing_entries = 0;
    let mut existing_versions = 0;
    for (entry, path) in &snapshot.entries {
        let slug = entry
            .slug
            .as_deref()
            .with_context(|| format!("Orbit document entry {} has no Project", entry.id))?;
        let project = if let Some(&id) = projects.get(slug) {
            id
        } else {
            let row = db
                .query("SELECT id FROM projects WHERE slug = ?1")
                .bind(slug)
                .select_one()
                .await
                .map_err(database_error)?
                .with_context(|| format!("destination Project {slug} is missing"))?;
            let id = row.try_get::<i64>(0).map_err(database_error)?;
            projects.insert(slug, id);
            id
        };
        existing_entries += usize::from(store_entry(db, entry, project, mode).await?);
        if mode == Mode::Apply {
            index(db, entry, project, path, bodies).await?;
        }
    }
    for version in &snapshot.versions {
        existing_versions += usize::from(store_version(db, version, mode).await?);
    }
    Ok(Report {
        dry_run: mode == Mode::DryRun,
        entries: Counts::new(
            snapshot.entries.len(),
            snapshot.skipped_entries,
            existing_entries,
        ),
        versions: Counts::new(
            snapshot.versions.len(),
            snapshot.skipped_versions,
            existing_versions,
        ),
        verified_objects: snapshot.versions.len(),
    })
}

async fn store_entry(db: &Connection, entry: &Entry, project: i64, mode: Mode) -> Result<bool> {
    let bind = |query: Query<'static>| {
        query
            .bind(entry.id)
            .bind(project)
            .bind(entry.parent_id)
            .bind(&entry.kind)
            .bind(&entry.name)
            .bind(entry.revision)
            .bind(entry.current_version_id)
            .bind(entry.archived_at.as_deref())
            .bind(&entry.created_at)
            .bind(&entry.updated_at)
    };
    let rows = bind(db.query(
        "SELECT (id, project_id, parent_id, kind, name, revision, current_version_id, archived_at, created_at, updated_at)
             IS (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         FROM project_document_entries
         WHERE id = ?1 OR (project_id = ?2 AND coalesce(parent_id, 0) = coalesce(?3, 0) AND name = ?5)",
    )).select().await.map_err(database_error)?;
    let existing = already_present(&rows, "entry", entry.id)?;
    if !existing && mode == Mode::Apply {
        let inserted = bind(db.query(
            "INSERT INTO project_document_entries
                (id, project_id, parent_id, kind, name, revision, current_version_id, archived_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
        )).insert_returning_id().await.map_err(database_error).context("insert destination document entry")?;
        ensure!(
            inserted == Some(entry.id),
            "destination entry count mismatch for {}",
            entry.id
        );
    }
    Ok(existing)
}

async fn store_version(db: &Connection, version: &Version, mode: Mode) -> Result<bool> {
    let id = version.id;
    if let Some(author) = version.author.as_deref() {
        ensure!(
            db.query("SELECT 1 FROM nodes WHERE name = ?1")
                .bind(author)
                .select_one()
                .await
                .map_err(database_error)?
                .is_some(),
            "destination author node {author} is missing for Orbit document version {id}"
        );
    }
    ensure!(
        db.query("SELECT 1 FROM project_document_cleanup WHERE storage_key = ?1")
            .bind(&version.storage_key)
            .select_one()
            .await
            .map_err(database_error)?
            .is_none(),
        "the object for Orbit document version {id} is queued for deletion in the destination"
    );
    let bind = |query: Query<'static>| {
        query
            .bind(id)
            .bind(version.entry_id)
            .bind(version.number)
            .bind(&version.media_type)
            .bind(version.size_bytes)
            .bind(&version.sha256)
            .bind(&version.storage_key)
            .bind(version.author.as_deref())
            .bind(&version.created_at)
    };
    let rows = bind(db.query(
        "SELECT (id, entry_id, number, media_type, size_bytes, sha256, storage_key, created_by_node, created_at)
             IS (?1, ?2, ?3, ?4, ?5, ?6, ?7, (SELECT id FROM nodes WHERE name = ?8), ?9)
         FROM project_document_versions
         WHERE id = ?1 OR (entry_id = ?2 AND number = ?3) OR storage_key = ?7",
    )).select().await.map_err(database_error)?;
    let existing = already_present(&rows, "version", id)?;
    if !existing && mode == Mode::Apply {
        let inserted = bind(db.query(
            "INSERT INTO project_document_versions
                (id, entry_id, number, media_type, size_bytes, sha256, storage_key, created_by_node, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, COALESCE((SELECT id FROM nodes WHERE name = ?8), ?8), ?9) RETURNING id",
        )).insert_returning_id().await.map_err(database_error).context("insert destination document version")?;
        ensure!(
            inserted == Some(id),
            "destination version count mismatch for {id}"
        );
    }
    Ok(existing)
}

fn already_present(rows: &[Row], kind: &str, id: i64) -> Result<bool> {
    match rows {
        [] => Ok(false),
        [row] if row.try_get::<bool>(0).map_err(database_error)? => Ok(true),
        _ => bail!("destination metadata conflicts with Orbit document {kind} {id}"),
    }
}

async fn index(
    db: &Connection,
    entry: &Entry,
    project: i64,
    path: &str,
    bodies: &HashMap<i64, String>,
) -> Result<()> {
    let text = entry.current_version_id.and_then(|id| bodies.get(&id));
    db.query("DELETE FROM project_document_search WHERE rowid = ?1")
        .bind(entry.id)
        .delete()
        .await
        .map_err(database_error)?;
    db.query(
        "INSERT INTO project_document_search (rowid, project, name, path, body, body_version)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(entry.id)
    .bind(project)
    .bind(&entry.name)
    .bind(path)
    .bind(text.map(String::as_str))
    .bind(entry.current_version_id)
    .insert()
    .await
    .map_err(database_error)?;
    Ok(())
}

#[cfg(test)]
mod tests;
