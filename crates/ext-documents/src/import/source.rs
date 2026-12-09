//! A legacy SQLite snapshot and matching Orbit Documents recovery inventory.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::BufReader,
    path::Path,
};

use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, NaiveDateTime, SecondsFormat};
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use url::Url;

use crate::{documents::MAX_BYTES, entries};

#[derive(PartialEq, Eq)]
pub(super) struct Destination {
    pub(super) endpoint: Url,
    pub(super) region: String,
    pub(super) bucket: String,
}

impl Destination {
    fn parse((endpoint, region, bucket): (String, String, String)) -> Result<Self> {
        let endpoint = Url::parse(&endpoint).context("invalid source storage endpoint")?;
        Ok(Self {
            endpoint,
            region,
            bucket,
        })
    }
}

#[derive(Deserialize)]
struct Manifest {
    serialization_schema: String,
    report_state: String,
    fingerprint_algorithm: String,
    destination: (String, String, String),
    inventory_counts: Counts,
    verification: Vec<Verification>,
}

#[derive(Deserialize)]
struct Counts {
    project_document_entries: usize,
    project_document_versions: usize,
}

#[derive(Deserialize)]
struct Verification {
    version_id: i64,
    key: String,
    expected_size: i64,
    expected_sha256: String,
    size_bytes: Option<i64>,
    sha256: Option<String>,
    result: String,
}

impl Verification {
    fn matches(&self, row: &Version) -> bool {
        self.key == row.storage_key
            && self.expected_size == row.size_bytes
            && self.expected_sha256 == row.sha256
            && self.size_bytes == Some(row.size_bytes)
            && self.sha256.as_deref() == Some(&row.sha256)
            && self.result == "verified"
    }
}

pub(super) struct Entry {
    pub(super) id: i64,
    project_id: i64,
    pub(super) slug: Option<String>,
    pub(super) parent_id: Option<i64>,
    pub(super) kind: String,
    pub(super) name: String,
    pub(super) revision: i64,
    pub(super) current_version_id: Option<i64>,
    pub(super) archived_at: Option<String>,
    pub(super) created_at: String,
    pub(super) updated_at: String,
}

pub(super) struct Version {
    pub(super) id: i64,
    pub(super) entry_id: i64,
    pub(super) number: i64,
    pub(super) media_type: String,
    pub(super) size_bytes: i64,
    pub(super) sha256: String,
    pub(super) storage_key: String,
    pub(super) author: Option<String>,
    author_id: Option<i64>,
    pub(super) created_at: String,
}

pub(super) struct Snapshot {
    pub(super) destination: Destination,
    pub(super) entries: Vec<(Entry, String)>,
    pub(super) versions: Vec<Version>,
    pub(super) skipped_entries: usize,
    pub(super) skipped_versions: usize,
}

impl Snapshot {
    pub(super) fn read(database: &Path, manifest: &Path) -> Result<Self> {
        let file = File::open(manifest).context("open Orbit Documents inventory report")?;
        let manifest: Manifest =
            serde_json::from_reader(BufReader::new(file)).map_err(|error| {
                anyhow::anyhow!(
                    "invalid Orbit Documents inventory report at line {}, column {}",
                    error.line(),
                    error.column()
                )
            })?;
        ensure!(
            manifest.serialization_schema == "orbit-document-inventory-v1"
                && manifest.report_state == "complete"
                && manifest.fingerprint_algorithm == "sha256",
            "expected a complete orbit-document-inventory-v1 SHA-256 report"
        );
        let mut db = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("open the read-only Orbit SQLite snapshot")?;
        let tx = db.transaction()?;
        let destination = Destination::parse(
            tx.query_row(
                "SELECT endpoint, region, bucket FROM project_document_storages WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .context("read Orbit document storage destination")?,
        )?;
        ensure!(
            destination == Destination::parse(manifest.destination)?,
            "Orbit snapshot and inventory report name different S3 destinations"
        );
        let entries = load_entries(&tx).context("read Orbit document entries")?;
        let versions = load_versions(&tx).context("read Orbit document versions")?;
        tx.commit()?;
        ensure!(
            entries.len() == manifest.inventory_counts.project_document_entries
                && versions.len() == manifest.inventory_counts.project_document_versions,
            "Orbit snapshot row counts ({} entries, {} versions) differ from the inventory report ({} entries, {} versions)",
            entries.len(),
            versions.len(),
            manifest.inventory_counts.project_document_entries,
            manifest.inventory_counts.project_document_versions,
        );
        Self::prepare(destination, entries, versions, manifest.verification)
    }

    fn prepare(
        destination: Destination,
        entries: BTreeMap<i64, Entry>,
        versions: Vec<Version>,
        verification: Vec<Verification>,
    ) -> Result<Self> {
        let entry_count = entries.len();
        let version_count = versions.len();
        ensure!(
            verification.len() == version_count,
            "inventory verification count differs from the Orbit version count"
        );
        let mut verification = verification
            .into_iter()
            .map(|record| (record.version_id, record))
            .collect::<HashMap<_, _>>();
        ensure!(
            verification.len() == version_count,
            "inventory contains duplicate version verification IDs"
        );
        let mut paths = HashMap::new();
        let mut siblings = HashSet::new();
        for entry in entries.values() {
            if let Some((depth, path)) = lineage(entry, &entries)? {
                ensure!(
                    matches!(entry.kind.as_str(), "file" | "folder")
                        && entry.id > 0
                        && entry.revision > 0
                        && entries::normalized_name(&entry.name)
                            .is_ok_and(|name| name == entry.name),
                    "invalid metadata for Orbit document entry {}",
                    entry.id
                );
                ensure!(
                    siblings.insert((entry.project_id, entry.parent_id, &entry.name)),
                    "duplicate sibling name at Orbit document entry {}",
                    entry.id
                );
                paths.insert(entry.id, (depth, path));
            }
        }
        let mut latest = HashMap::<_, (i64, i64)>::new();
        let mut keys = HashSet::new();
        let mut numbers = HashSet::new();
        let mut retained_versions = Vec::new();
        for mut version in versions {
            let id = version.id;
            let record = verification.remove(&id).with_context(|| {
                format!("inventory has no verification for Orbit document version {id}")
            })?;
            let entry = entries
                .get(&version.entry_id)
                .with_context(|| format!("Orbit document version {id} has no entry"))?;
            if !paths.contains_key(&entry.id) {
                continue;
            }
            ensure!(
                entry.kind == "file"
                    && id > 0
                    && version.number > 0
                    && usize::try_from(version.size_bytes).is_ok_and(|size| size <= MAX_BYTES),
                "invalid metadata for Orbit document version {id}"
            );
            ensure!(
                version.author_id.is_none() || version.author.is_some(),
                "Orbit document version {id} has an unknown author node"
            );
            ensure!(
                keys.insert(version.storage_key.clone())
                    && numbers.insert((entry.id, version.number)),
                "duplicate object key or history number for Orbit document version {id}"
            );
            ensure!(
                record.matches(&version),
                "inventory size or SHA-256 verification differs for Orbit document version {id}"
            );
            let marker = latest.entry(entry.id).or_insert((version.number, id));
            *marker = (*marker).max((version.number, id));
            version.created_at = timestamp(&version.created_at)
                .with_context(|| format!("invalid timestamp for Orbit document version {id}"))?;
            retained_versions.push(version);
        }
        let mut ordered = Vec::new();
        for (id, mut entry) in entries {
            let Some((depth, path)) = paths.remove(&id) else {
                continue;
            };
            let current = latest.get(&id).map(|&(_, version)| version);
            ensure!(
                entry.current_version_id == current
                    && (entry.kind == "folder" || current.is_some()),
                "invalid current version for Orbit document entry {id}"
            );
            let normalize = |value: &str| {
                timestamp(value)
                    .with_context(|| format!("invalid timestamp for Orbit document entry {id}"))
            };
            entry.created_at = normalize(&entry.created_at)?;
            entry.updated_at = normalize(&entry.updated_at)?;
            entry.archived_at = entry.archived_at.as_deref().map(normalize).transpose()?;
            ordered.push((depth, entry, path));
        }
        ordered.sort_by_key(|(depth, entry, _)| (*depth, entry.id));
        Ok(Self {
            destination,
            skipped_entries: entry_count - ordered.len(),
            skipped_versions: version_count - retained_versions.len(),
            entries: ordered
                .into_iter()
                .map(|(_, entry, path)| (entry, path))
                .collect(),
            versions: retained_versions,
        })
    }
}

fn lineage(entry: &Entry, entries: &BTreeMap<i64, Entry>) -> Result<Option<(usize, String)>> {
    let mut names = vec![entry.name.as_str()];
    let mut ancestor = entry;
    while let Some(parent) = ancestor.parent_id {
        ensure!(
            i64::try_from(names.len())? < entries::MAX_DEPTH,
            "Orbit document entry {} exceeds the maximum tree depth or has a cycle",
            entry.id
        );
        ancestor = entries
            .get(&parent)
            .with_context(|| format!("Orbit document entry {} has a missing parent", entry.id))?;
        ensure!(
            ancestor.project_id == entry.project_id && ancestor.kind == "folder",
            "invalid parent for Orbit document entry {}",
            entry.id
        );
        names.push(&ancestor.name);
    }
    if ancestor.kind == "folder" && ancestor.name == "agent" {
        return Ok(None);
    }
    names.reverse();
    Ok(Some((names.len(), names.join("/"))))
}

fn timestamp(value: &str) -> Result<String> {
    let time = DateTime::parse_from_rfc3339(value)
        .map(|time| time.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f").map(|time| time.and_utc())
        })?;
    Ok(time.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

fn load_entries(db: &Connection) -> rusqlite::Result<BTreeMap<i64, Entry>> {
    let mut statement = db.prepare(
        "SELECT e.id, e.project_id, p.slug, e.parent_id, e.kind, e.name, e.revision,
                e.current_version_id, e.archived_at, e.created_at, e.updated_at
         FROM project_document_entries e LEFT JOIN projects p ON p.id = e.project_id",
    )?;
    statement
        .query_map([], |row| {
            let id = row.get(0)?;
            Ok((
                id,
                Entry {
                    id,
                    project_id: row.get(1)?,
                    slug: row.get(2)?,
                    parent_id: row.get(3)?,
                    kind: row.get(4)?,
                    name: row.get(5)?,
                    revision: row.get(6)?,
                    current_version_id: row.get(7)?,
                    archived_at: row.get(8)?,
                    created_at: row.get(9)?,
                    updated_at: row.get(10)?,
                },
            ))
        })?
        .collect()
}

fn load_versions(db: &Connection) -> rusqlite::Result<Vec<Version>> {
    let mut statement = db.prepare(
        "SELECT v.id, v.entry_id, v.number, v.media_type, v.size_bytes, v.sha256,
                v.storage_key, n.name, v.created_by_node_id, v.created_at
         FROM project_document_versions v LEFT JOIN nodes n ON n.id = v.created_by_node_id
         ORDER BY v.id",
    )?;
    statement
        .query_map([], |row| {
            Ok(Version {
                id: row.get(0)?,
                entry_id: row.get(1)?,
                number: row.get(2)?,
                media_type: row.get(3)?,
                size_bytes: row.get(4)?,
                sha256: row.get(5)?,
                storage_key: row.get(6)?,
                author: row.get(7)?,
                author_id: row.get(8)?,
                created_at: row.get(9)?,
            })
        })?
        .collect()
}
