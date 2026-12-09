//! SQLite document tree and version metadata.

use std::sync::LazyLock;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{SecondsFormat, Utc};
use laravel::db::{Connection, Row};
use orbit_extension::{HostResult, Refusal};
use serde::{Deserialize, Serialize};
use serde_json::json;
use unicode_normalization::UnicodeNormalization as _;

pub(super) const MAX_DEPTH: i64 = 32;
const PAGE_SIZE: u16 = 50;

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    File,
    Folder,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
        }
    }

    fn rank(self) -> i64 {
        i64::from(self == Self::File)
    }
}

#[derive(Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    #[default]
    Active,
    Archived,
    All,
}

impl State {
    fn archived(&self) -> Option<bool> {
        match self {
            Self::Active => Some(false),
            Self::Archived => Some(true),
            Self::All => None,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct List {
    parent_id: Option<i64>,
    #[serde(default)]
    state: State,
    kind: Option<Kind>,
    cursor: Option<String>,
    limit: Option<u16>,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct CursorScope {
    project: i64,
    parent: Option<i64>,
    state: State,
    kind: Option<Kind>,
}

#[derive(Deserialize, Serialize)]
struct Position {
    kind: Kind,
    name: String,
    id: i64,
}

#[derive(Serialize)]
pub(super) struct Entry {
    pub id: i64,
    project_id: i64,
    pub kind: Kind,
    parent_id: Option<i64>,
    pub name: String,
    pub revision: i64,
    archived_at: Option<String>,
    created_at: String,
    updated_at: String,
    path: String,
    is_archived: bool,
    pub current_version: Option<Version>,
}

#[derive(Serialize)]
pub(super) struct Version {
    pub id: i64,
    pub number: i64,
    pub media_type: String,
    pub size_bytes: usize,
    pub sha256: String,
    created_at: String,
    created_by_node: Option<String>,
    #[serde(skip)]
    pub storage_key: String,
}

impl Version {
    fn from_row(row: &Row, id: i64, offset: usize) -> HostResult<Self> {
        let size: i64 = row.try_get(offset + 2).map_err(database_error)?;
        Ok(Self {
            id,
            number: row.try_get(offset).map_err(database_error)?,
            media_type: row.try_get(offset + 1).map_err(database_error)?,
            size_bytes: usize::try_from(size).map_err(|_| internal())?,
            sha256: row.try_get(offset + 3).map_err(database_error)?,
            created_at: row.try_get(offset + 4).map_err(database_error)?,
            created_by_node: row.try_get(offset + 5).map_err(database_error)?,
            storage_key: row.try_get(offset + 6).map_err(database_error)?,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Update {
    expected_revision: i64,
    #[serde(default, deserialize_with = "supplied")]
    name: Option<String>,
    #[serde(default)]
    parent_id: ParentChange,
}

#[derive(Default)]
enum ParentChange {
    #[default]
    Keep,
    Move(Option<i64>),
}

impl<'de> Deserialize<'de> for ParentChange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::deserialize(deserializer).map(Self::Move)
    }
}

pub(super) fn supplied<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

pub(super) struct NewEntry {
    pub kind: Kind,
    pub name: String,
    pub parent_id: Option<i64>,
}

pub(super) struct NewVersion<'a> {
    pub media_type: &'a str,
    pub size_bytes: usize,
    pub sha256: &'a str,
    pub storage_key: &'a str,
    pub author: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(super) enum Precondition {
    Version(i64),
    Revision(i64),
}

// Keep the entry and its current version in one read. Paths are derived from parent links.
macro_rules! entry_columns {
    () => {
        "e.id, e.kind, e.parent_id, e.name, e.revision, e.archived_at, e.created_at, e.updated_at,
         v.id, v.number, v.media_type, v.size_bytes, v.sha256, v.created_at, v.created_by_node, v.storage_key"
    };
}

mod search;
pub(super) use search::{Search, index_body, search, unindexed_versions};

#[derive(Clone, Copy, Default)]
struct ParentView<'a> {
    path: &'a str,
    archived: bool,
}

impl Entry {
    pub(super) fn version(&self) -> HostResult<&Version> {
        self.require_file()?;
        self.current_version.as_ref().ok_or_else(not_found)
    }

    fn require_file(&self) -> HostResult<()> {
        if self.kind != Kind::File {
            return Err(Refusal::new(
                422,
                "project_documents.not_file",
                "A folder has no content.",
            ));
        }
        Ok(())
    }

    pub(super) fn check_content_change(&self, precondition: Precondition) -> HostResult<&Version> {
        let current = self.version()?;
        match precondition {
            Precondition::Version(id) if current.id != id => {
                return Err(Refusal::conflict(
                    "project_documents.version_conflict",
                    "Document content has changed.",
                )
                .with_details(json!({"entry_id": self.id, "current_version": current.id})));
            }
            Precondition::Revision(revision) => self.check_revision(revision)?,
            Precondition::Version(_) => {}
        }
        active(self)?;
        Ok(current)
    }

    fn check_revision(&self, expected: i64) -> HostResult<()> {
        if self.revision != expected {
            return Err(Refusal::conflict(
                "project_documents.revision_conflict",
                "Document has changed.",
            )
            .with_details(json!({"entry_id": self.id, "current_revision": self.revision})));
        }
        Ok(())
    }

    fn from_row(row: &Row, project_id: i64, parent: ParentView<'_>) -> HostResult<Self> {
        let name: String = row.try_get(3).map_err(database_error)?;
        let archived_at: Option<String> = row.try_get(5).map_err(database_error)?;
        let current_version = row
            .try_get::<Option<i64>>(8)
            .map_err(database_error)?
            .map(|id| Version::from_row(row, id, 9))
            .transpose()?;
        Ok(Self {
            id: row.try_get(0).map_err(database_error)?,
            project_id,
            kind: match row.try_get::<String>(1).map_err(database_error)?.as_str() {
                "file" => Kind::File,
                "folder" => Kind::Folder,
                _ => return Err(internal()),
            },
            parent_id: row.try_get(2).map_err(database_error)?,
            path: if parent.path.is_empty() {
                name.clone()
            } else {
                format!("{}/{name}", parent.path)
            },
            name,
            revision: row.try_get(4).map_err(database_error)?,
            is_archived: parent.archived || archived_at.is_some(),
            archived_at,
            created_at: row.try_get(6).map_err(database_error)?,
            updated_at: row.try_get(7).map_err(database_error)?,
            current_version,
        })
    }
}

struct Located {
    entry: Entry,
    depth: i64,
}

async fn locate(db: &Connection, project: i64, entry: i64) -> HostResult<Located> {
    let row = db.query(concat!(
        "WITH RECURSIVE parents(id, parent_id, path, archived, depth) AS (
            SELECT id, parent_id, '', 0, 1 FROM project_document_entries
            WHERE project_id = ?1 AND id = ?2
            UNION ALL
            SELECT p.id, p.parent_id, CASE WHEN a.path = '' THEN p.name ELSE p.name || '/' || a.path END,
                   a.archived OR p.archived_at IS NOT NULL, a.depth + 1
            FROM parents a JOIN project_document_entries p ON p.project_id = ?1 AND p.id = a.parent_id
            WHERE a.depth <= ?3
         ) SELECT ", entry_columns!(), ", a.path, a.archived, a.depth
         FROM parents a JOIN project_document_entries e ON e.id = ?2
         LEFT JOIN project_document_versions v ON v.id = e.current_version_id
         WHERE a.parent_id IS NULL"
    )).bind(project).bind(entry).bind(MAX_DEPTH).select_one().await.map_err(database_error)?
        .ok_or_else(not_found)?;
    let path: String = row.try_get(16).map_err(database_error)?;
    let archived: bool = row.try_get(17).map_err(database_error)?;
    Ok(Located {
        entry: Entry::from_row(
            &row,
            project,
            ParentView {
                path: &path,
                archived,
            },
        )?,
        depth: row.try_get(18).map_err(database_error)?,
    })
}

pub(super) async fn show(db: &Connection, project: i64, entry: i64) -> HostResult<Entry> {
    Ok(locate(db, project, entry).await?.entry)
}

pub(super) async fn version(
    db: &Connection,
    entry: &mut Entry,
    version: Option<i64>,
) -> HostResult<Version> {
    entry.require_file()?;
    if let Some(version) = version {
        positive("version", version)?;
        let row = db.query("SELECT number, media_type, size_bytes, sha256, created_at, created_by_node, storage_key
                            FROM project_document_versions WHERE entry_id = ?1 AND id = ?2")
            .bind(entry.id).bind(version).select_one().await.map_err(database_error)?
            .ok_or_else(not_found)?;
        Version::from_row(&row, version, 0)
    } else {
        entry.current_version.take().ok_or_else(not_found)
    }
}

#[derive(Deserialize)]
pub(super) struct VersionPage {
    cursor: Option<String>,
    limit: Option<u16>,
}

pub(super) async fn versions(
    db: &Connection,
    entry: &Entry,
    page: VersionPage,
) -> HostResult<(Vec<Version>, Option<String>)> {
    entry.require_file()?;
    let limit = page_size(page.limit)?;
    let before = page
        .cursor
        .as_deref()
        .map(|cursor| {
            let (id, number): (i64, i64) = decode_cursor(cursor)?;
            if id != entry.id || number < 1 {
                return Err(invalid_cursor());
            }
            Ok(number)
        })
        .transpose()?;
    let rows = db
        .query("SELECT id, number, media_type, size_bytes, sha256, created_at, created_by_node, storage_key
                FROM project_document_versions WHERE entry_id = ?1 AND (?2 IS NULL OR number < ?2)
                ORDER BY number DESC LIMIT ?3")
        .bind(entry.id)
        .bind(before)
        .bind(i64::from(limit) + 1)
        .select()
        .await
        .map_err(database_error)?;
    let versions = rows
        .iter()
        .take(usize::from(limit))
        .map(|row| Version::from_row(row, row.try_get(0).map_err(database_error)?, 1))
        .collect::<HostResult<Vec<_>>>()?;
    let next = if rows.len() > versions.len() {
        let last = versions.last().ok_or_else(internal)?;
        Some(encode_cursor((entry.id, last.number))?)
    } else {
        None
    };
    Ok((versions, next))
}

pub(super) async fn list(
    db: &Connection,
    project: i64,
    query: List,
) -> HostResult<(Vec<Entry>, Option<String>)> {
    let limit = page_size(query.limit)?;
    let parent = folder(db, project, query.parent_id).await?;
    let parent_view = parent
        .as_ref()
        .map_or_else(ParentView::default, |p| ParentView {
            path: &p.entry.path,
            archived: p.entry.is_archived,
        });
    let scope = CursorScope {
        project,
        parent: query.parent_id,
        state: query.state,
        kind: query.kind,
    };
    let marker = query
        .cursor
        .as_deref()
        .map(|cursor| {
            let (cursor_scope, position): (CursorScope, Position) = decode_cursor(cursor)?;
            if cursor_scope != scope || position.id < 1 {
                return Err(invalid_cursor());
            }
            Ok(position)
        })
        .transpose()?;
    let rows = db
        .query(concat!(
            "SELECT ",
            entry_columns!(),
            " FROM project_document_entries e
         LEFT JOIN project_document_versions v ON v.id = e.current_version_id
         WHERE e.project_id = ?1 AND coalesce(e.parent_id, 0) = coalesce(?2, 0)
           AND (?3 IS NULL OR e.kind = ?3)
           AND (?4 IS NULL OR (?5 OR e.archived_at IS NOT NULL) = ?4)
           AND (?6 IS NULL OR ((e.kind = 'file'), e.name, e.id) > (?6, ?7, ?8))
         ORDER BY (e.kind = 'file'), e.name, e.id LIMIT ?9"
        ))
        .bind(project)
        .bind(scope.parent)
        .bind(scope.kind.map(Kind::as_str))
        .bind(scope.state.archived())
        .bind(parent_view.archived)
        .bind(marker.as_ref().map(|m| m.kind.rank()))
        .bind(marker.as_ref().map(|m| m.name.as_str()))
        .bind(marker.as_ref().map(|m| m.id))
        .bind(i64::from(limit) + 1)
        .select()
        .await
        .map_err(database_error)?;
    let entries = rows
        .iter()
        .take(usize::from(limit))
        .map(|row| Entry::from_row(row, project, parent_view))
        .collect::<HostResult<Vec<_>>>()?;
    let cursor = if rows.len() > entries.len() {
        let last = entries.last().ok_or_else(internal)?;
        let marker = Position {
            kind: last.kind,
            name: last.name.clone(),
            id: last.id,
        };
        Some(encode_cursor((&scope, marker))?)
    } else {
        None
    };
    Ok((entries, cursor))
}

fn page_size(limit: Option<u16>) -> HostResult<u16> {
    let limit = limit.unwrap_or(PAGE_SIZE);
    if !(1..=100).contains(&limit) {
        return Err(invalid("limit", "Use a page size from 1 to 100."));
    }
    Ok(limit)
}

fn invalid_cursor() -> Refusal {
    invalid("cursor", "Cursor is invalid for these filters.")
}

fn encode_cursor(value: impl Serialize) -> HostResult<String> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&value).map_err(|_| internal())?))
}

fn decode_cursor<T: serde::de::DeserializeOwned>(cursor: &str) -> HostResult<T> {
    if cursor.len() > 4096 {
        return Err(invalid_cursor());
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| invalid_cursor())?;
    serde_json::from_slice(&bytes).map_err(|_| invalid_cursor())
}

pub(super) async fn transaction<T>(
    db: &Connection,
    work: impl AsyncFnOnce() -> HostResult<T>,
) -> HostResult<T> {
    let mut refusal = None;
    let result = db
        .transaction(async |_| match work().await {
            Ok(value) => Ok(value),
            Err(error) => {
                refusal = Some(error);
                Err(laravel::Error::msg("Document request refused"))
            }
        })
        .await;
    refusal.map_or_else(|| result.map_err(database_error), Err)
}

pub(super) async fn check_create(
    db: &Connection,
    project: i64,
    input: &NewEntry,
) -> HostResult<()> {
    destination(folder(db, project, input.parent_id).await?.as_ref(), 1)?;
    unique_name(db, project, input.parent_id, &input.name, None).await
}

pub(super) async fn insert(
    db: &Connection,
    project: i64,
    input: NewEntry,
    version: Option<NewVersion<'_>>,
) -> HostResult<Entry> {
    check_create(db, project, &input).await?;
    let now = timestamp();
    let id = db.query("INSERT INTO project_document_entries (project_id, parent_id, kind, name, created_at, updated_at)
                       VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id")
        .bind(project).bind(input.parent_id).bind(input.kind.as_str()).bind(input.name).bind(&now)
        .scalar::<i64>().await.map_err(database_error)?.ok_or_else(internal)?;
    if let Some(version) = version {
        let version_id = insert_version(db, id, 1, version, &now).await?;
        db.query("UPDATE project_document_entries SET current_version_id = ?1 WHERE id = ?2")
            .bind(version_id)
            .bind(id)
            .update()
            .await
            .map_err(database_error)?;
    }
    show(db, project, id).await
}

async fn insert_version(
    db: &Connection,
    entry: i64,
    number: i64,
    version: NewVersion<'_>,
    now: &str,
) -> HostResult<i64> {
    let size = i64::try_from(version.size_bytes).map_err(|_| internal())?;
    db.query("INSERT INTO project_document_versions
              (entry_id, number, media_type, size_bytes, sha256, storage_key, created_by_node, created_at)
              VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) RETURNING id")
        .bind(entry).bind(number).bind(version.media_type).bind(size).bind(version.sha256)
        .bind(version.storage_key).bind(version.author).bind(now)
        .scalar::<i64>().await.map_err(database_error)?.ok_or_else(internal)
}

// Called in the publication transaction after S3 has accepted the new object.
pub(super) async fn publish_content(
    db: &Connection,
    entry: &Entry,
    precondition: Precondition,
    version: Option<NewVersion<'_>>,
) -> HostResult<Entry> {
    let fresh = show(db, entry.project_id, entry.id).await?;
    let current = fresh.check_content_change(precondition)?;
    let Some(version) = version else {
        return Ok(fresh);
    };
    let now = timestamp();
    let number = current.number.checked_add(1).ok_or_else(internal)?;
    let version = insert_version(db, entry.id, number, version, &now).await?;
    db.query(
        "UPDATE project_document_entries SET current_version_id = ?1, revision = revision + 1,
              updated_at = ?2 WHERE id = ?3",
    )
    .bind(version)
    .bind(now)
    .bind(entry.id)
    .update()
    .await
    .map_err(database_error)?;
    show(db, entry.project_id, entry.id).await
}

pub(super) async fn update(
    db: &Connection,
    project: i64,
    id: i64,
    changes: Update,
) -> HostResult<Entry> {
    positive("expected_revision", changes.expected_revision)?;
    if changes.name.is_none() && matches!(changes.parent_id, ParentChange::Keep) {
        return Err(invalid("entry", "Supply name or parent_id."));
    }
    let entry = show(db, project, id).await?;
    entry.check_revision(changes.expected_revision)?;
    active(&entry)?;
    let name = changes
        .name
        .map_or_else(|| Ok(entry.name.clone()), |name| normalized_name(&name))?;
    let parent = match changes.parent_id {
        ParentChange::Keep => entry.parent_id,
        ParentChange::Move(parent) => parent,
    };
    if parent == entry.parent_id && name == entry.name {
        return Ok(entry);
    }
    if parent != entry.parent_id {
        let folder = folder(db, project, parent).await?;
        let row = db
            .query(
                "WITH RECURSIVE subtree(id, depth) AS (
                    SELECT ?2, 1 UNION ALL SELECT e.id, s.depth + 1 FROM subtree s
                    JOIN project_document_entries e ON e.project_id = ?1 AND coalesce(e.parent_id, 0) = s.id
                    WHERE s.depth <= ?4)
                SELECT max(depth), coalesce(max(id = ?3), 0) FROM subtree",
            )
            .bind(project)
            .bind(id)
            .bind(parent)
            .bind(MAX_DEPTH)
            .select_one()
            .await
            .map_err(database_error)?
            .ok_or_else(internal)?;
        if row.try_get::<bool>(1).map_err(database_error)? {
            return Err(invalid(
                "parent_id",
                "A document cannot move into its own subtree.",
            ));
        }
        destination(folder.as_ref(), row.try_get(0).map_err(database_error)?)?;
    }
    unique_name(db, project, parent, &name, Some(id)).await?;
    db.query(
        "UPDATE project_document_entries SET name = ?1, parent_id = ?2, revision = revision + 1,
              updated_at = ?3 WHERE id = ?4",
    )
    .bind(name)
    .bind(parent)
    .bind(timestamp())
    .bind(id)
    .update()
    .await
    .map_err(database_error)?;
    show(db, project, id).await
}

#[derive(Clone, Copy)]
pub(super) enum ArchiveChange {
    Archive,
    Restore,
}

pub(super) async fn set_archive(
    db: &Connection,
    project: i64,
    id: i64,
    expected_revision: i64,
    change: ArchiveChange,
) -> HostResult<Entry> {
    let entry = show(db, project, id).await?;
    entry.check_revision(expected_revision)?;
    let now = timestamp();
    let archived_at = match change {
        ArchiveChange::Archive if entry.archived_at.is_some() => return Ok(entry),
        ArchiveChange::Archive => Some(now.as_str()),
        ArchiveChange::Restore => {
            if let Some(parent) = entry.parent_id {
                active(&show(db, project, parent).await?)?;
            }
            if entry.archived_at.is_none() {
                return Ok(entry);
            }
            None
        }
    };
    db.query(
        "UPDATE project_document_entries SET archived_at = ?1, revision = revision + 1,
                    updated_at = ?2 WHERE id = ?3",
    )
    .bind(archived_at)
    .bind(now)
    .bind(id)
    .update()
    .await
    .map_err(database_error)?;
    show(db, project, id).await
}

#[derive(Deserialize)]
pub(super) struct Destroy {
    pub expected_revision: i64,
    #[serde(default)]
    recursive: bool,
}

// Used by both statements so the queued keys and deleted subtree have identical scope.
macro_rules! subtree {
    () => {
        "WITH RECURSIVE subtree(id) AS (
            SELECT ?2 UNION ALL SELECT e.id FROM subtree s JOIN project_document_entries e
              ON e.project_id = ?1 AND coalesce(e.parent_id, 0) = s.id
        ) "
    };
}

pub(super) async fn destroy(
    db: &Connection,
    project: i64,
    id: i64,
    input: Destroy,
) -> HostResult<Vec<String>> {
    let entry = show(db, project, id).await?;
    entry.check_revision(input.expected_revision)?;
    if entry.kind == Kind::Folder
        && !input.recursive
        && db.query("SELECT id FROM project_document_entries WHERE project_id = ?1 AND coalesce(parent_id, 0) = ?2 LIMIT 1")
            .bind(project).bind(id).scalar::<i64>().await.map_err(database_error)?.is_some()
    {
        return Err(Refusal::conflict(
            "project_documents.folder_not_empty",
            "Folder is not empty. Supply recursive to remove its descendants.",
        ));
    }
    let keys = db
        .query(concat!(
            subtree!(),
            "INSERT INTO project_document_cleanup (storage_key, created_at)
         SELECT storage_key, ?3 FROM project_document_versions WHERE entry_id IN subtree
         RETURNING storage_key"
        ))
        .bind(project)
        .bind(id)
        .bind(timestamp())
        .update_returning_all()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect::<HostResult<_>>()?;
    db.query(concat!(
        subtree!(),
        "DELETE FROM project_document_entries WHERE project_id = ?1 AND id IN subtree"
    ))
    .bind(project)
    .bind(id)
    .delete()
    .await
    .map_err(database_error)?;
    Ok(keys)
}

async fn folder(db: &Connection, project: i64, parent: Option<i64>) -> HostResult<Option<Located>> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    positive("parent_id", parent)?;
    let folder = locate(db, project, parent).await?;
    if folder.entry.kind != Kind::Folder {
        return Err(invalid("parent_id", "The parent must be a folder."));
    }
    Ok(Some(folder))
}

fn destination(folder: Option<&Located>, height: i64) -> HostResult<()> {
    if let Some(folder) = folder {
        active(&folder.entry)?;
    }
    if folder.map_or(0, |p| p.depth) + height > MAX_DEPTH {
        return Err(invalid(
            "parent_id",
            "The document tree cannot exceed 32 entries in depth.",
        ));
    }
    Ok(())
}

fn active(entry: &Entry) -> HostResult<()> {
    if entry.is_archived {
        return Err(Refusal::conflict(
            "project_documents.archived",
            "Document or parent is archived.",
        ));
    }
    Ok(())
}

async fn unique_name(
    db: &Connection,
    project: i64,
    parent: Option<i64>,
    name: &str,
    except: Option<i64>,
) -> HostResult<()> {
    if db
        .query(
            "SELECT id FROM project_document_entries
                WHERE project_id = ?1 AND coalesce(parent_id, 0) = coalesce(?2, 0) AND name = ?3
                  AND (?4 IS NULL OR id != ?4)",
        )
        .bind(project)
        .bind(parent)
        .bind(name)
        .bind(except)
        .scalar::<i64>()
        .await
        .map_err(database_error)?
        .is_some()
    {
        return Err(Refusal::conflict(
            "project_documents.name_conflict",
            "A sibling reserves this name.",
        ));
    }
    Ok(())
}

pub(super) fn normalized_name(name: &str) -> HostResult<String> {
    static FORBIDDEN: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\\/\p{C}]").expect("valid document name pattern"));
    let normalized: String = name.nfc().collect();
    if normalized.is_empty()
        || normalized.len() > 255
        || normalized.trim() != normalized
        || matches!(normalized.as_str(), "." | "..")
        || FORBIDDEN.is_match(&normalized)
    {
        return Err(invalid(
            "name",
            "Use a name of 1 to 255 bytes without paths, controls, or surrounding whitespace.",
        ));
    }
    Ok(normalized)
}

pub(super) fn positive(field: &str, value: i64) -> HostResult<()> {
    if value < 1 {
        return Err(invalid(field, "Use a positive integer."));
    }
    Ok(())
}

pub(super) fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn invalid(field: &str, message: &str) -> Refusal {
    Refusal::new(422, "validation.failed", "The request data is invalid.")
        .with_details(json!({field: [message]}))
}

pub(super) fn not_found() -> Refusal {
    Refusal::new(
        404,
        "project_documents.not_found",
        "Document was not found.",
    )
}

pub(super) fn database_error(_: laravel::Error) -> Refusal {
    internal()
}

pub(super) fn internal() -> Refusal {
    Refusal::new(500, "internal", "Could not read or save Project Documents.")
}
