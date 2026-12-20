//! Hub annotation screenshots: durable files under `<data_dir>/annotation-assets/`, beside the Gateway's database,
//! with their metadata in `annotation_assets` ([`crate::db::annotation_assets`]). Unlike the transfer buckets above,
//! nothing here expires: a screenshot stays until the task archive purge or its annotation's removal removes it.
//!
//! Those delete the row and queue its file in `annotation_purge_files` in their own transaction; a file is never
//! unlinked inside a transaction that could still roll back. [`Store::drain_purged`] unlinks the queued files after
//! the commit, and [`Store::sweep`] retries whatever a failed unlink or a stopped Gateway left, at startup.
//!
//! An upload streams through [`Store::ingest`] into a temp file under `.tmp/`: it counts and hashes each chunk,
//! refuses the chunk that would pass [`MAX_BYTES`] before writing it, reads the format and dimensions from the first
//! bytes ([`header`]) and checks them against the declared type, and at the end checks that the file is whole. The
//! temp file goes away when anything fails, and when the upload is dropped half way.
//!
//! [`Store::attach`] then publishes the staged file to its annotation in one transaction: the annotation must be the
//! caller's and live, and may have no other screenshot. The same bytes again (the same SHA-256) answer with the stored
//! screenshot and store nothing; other bytes are a conflict. A screenshot is never replaced.
//!
//! Hub backups hold the database, not these files. After a database-only restore, [`Store::open`] answers a row whose
//! file is gone as [`Fetch::Unavailable`] and leaves the row alone.

pub mod header;

use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use futures::{Stream, StreamExt as _};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

pub use self::header::Mime;
use self::header::{Header, Sniff};
use crate::db::annotation_assets::{self, Asset, Standing};
use crate::db::annotations::Owner;

/// The largest screenshot: 8 MiB, as Conn Station accepts.
pub const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// The store's directory under the Gateway's data directory.
pub const DIR: &str = "annotation-assets";

/// The temp directory under the store's, on the same file system so publishing is a rename.
const TEMP: &str = ".tmp";

/// How far into a file its header may end. Screenshots carry their frame header near the start; a JPEG with more than
/// this much metadata in front of it is refused rather than buffered.
const HEADER_WINDOW: usize = 1024 * 1024;

/// Why an upload was refused or could not be stored.
#[derive(Debug)]
pub enum IngestError {
    Empty,
    TooLarge,
    /// The upload ends before its header or its image does.
    Truncated,
    /// No PNG, JPEG or WebP signature.
    Unrecognized,
    Malformed(Mime, &'static str),
    Mismatch {
        declared: Mime,
        actual: Mime,
    },
    /// The client's stream failed, such as a dropped connection.
    Read(String),
    /// The Gateway could not write the file.
    Store(io::Error),
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("the screenshot is empty"),
            Self::TooLarge => write!(f, "a screenshot holds at most {MAX_BYTES} bytes"),
            Self::Truncated => f.write_str("the screenshot ends before its image does"),
            Self::Unrecognized => f.write_str("the screenshot is not a PNG, JPEG or WebP image"),
            Self::Malformed(mime, why) => write!(f, "the {mime} screenshot is malformed: {why}"),
            Self::Mismatch { declared, actual } => {
                write!(
                    f,
                    "the screenshot was declared as {declared} but is {actual}"
                )
            }
            Self::Read(e) => write!(f, "the screenshot could not be read: {e}"),
            Self::Store(e) => write!(f, "the screenshot could not be stored: {e}"),
        }
    }
}

impl std::error::Error for IngestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(e) => Some(e),
            _ => None,
        }
    }
}

impl IngestError {
    /// A stable code for API answers.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Empty => "annotation_asset.empty",
            Self::TooLarge => "annotation_asset.too_large",
            Self::Truncated => "annotation_asset.truncated",
            Self::Unrecognized => "annotation_asset.unsupported_type",
            Self::Malformed(..) => "annotation_asset.malformed",
            Self::Mismatch { .. } => "annotation_asset.type_mismatch",
            Self::Read(_) => "annotation_asset.unreadable",
            Self::Store(_) => "annotation_asset.store_unavailable",
        }
    }
}

/// What an upload counted while it streamed.
#[derive(Default)]
struct Tally {
    hash: Sha256,
    bytes: u64,
}

impl Tally {
    /// Counts one chunk; refuses it when it would take the upload past [`MAX_BYTES`].
    fn take(&mut self, chunk: &[u8]) -> Result<(), IngestError> {
        let bytes = self.bytes + chunk.len() as u64;
        if bytes > MAX_BYTES {
            return Err(IngestError::TooLarge);
        }
        self.bytes = bytes;
        self.hash.update(chunk);
        Ok(())
    }
}

/// An upload that passed every check, in its temp file. Dropping it removes the file.
#[derive(Debug)]
pub struct Staged {
    temp: tempfile::TempPath,
    pub sha256: String,
    pub bytes: u64,
    pub mime: Mime,
    pub width: u32,
    pub height: u32,
}

/// The answer to [`Store::attach`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attach {
    Created(Asset),
    /// The annotation already has these bytes; nothing was stored again.
    Replayed(Asset),
    /// The annotation already has another screenshot.
    Conflict,
    /// The caller removed the annotation.
    Removed,
    /// The annotation is bound to an archived Task: no screenshot is taken, not even the same bytes again.
    Archived,
    /// No such annotation, or another thread owns it.
    NotFound,
}

/// What [`Store::sweep`] cleared at startup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Swept {
    /// Temp files of uploads a stopped Gateway left half way.
    pub uploads: usize,
    /// Queued files of purged or removed screenshots unlinked now.
    pub purged: usize,
}

/// The answer to [`Store::open`].
#[derive(Debug)]
pub enum Fetch {
    Found {
        asset: Asset,
        file: tokio::fs::File,
    },
    /// The row exists but its file is gone or not the size it recorded, such as after a database-only restore.
    Unavailable(Asset),
    /// No such annotation, another thread owns it, or it has no screenshot.
    NotFound,
}

/// The screenshot files under one directory.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The store beside the Gateway database at `database`: `<data_dir>/annotation-assets`.
    #[must_use]
    pub fn beside(database: &Path) -> Self {
        Self::new(database.parent().unwrap_or(Path::new("")).join(DIR))
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn temp_dir(&self) -> PathBuf {
        self.root.join(TEMP)
    }

    /// Removes the temp files a stopped Gateway left and unlinks the files still queued in `annotation_purge_files`
    /// ([`Self::drain_purged`]). Call once at startup, before uploads are accepted: an upload in progress keeps its
    /// file there.
    pub async fn sweep(&self) -> laravel::Result<Swept> {
        let uploads = self.sweep_uploads().await.map_err(|e| {
            laravel::Error::msg(format!("sweep unfinished screenshot uploads: {e}"))
        })?;
        let purged = self.drain_purged().await?;
        Ok(Swept { uploads, purged })
    }

    async fn sweep_uploads(&self) -> io::Result<usize> {
        let mut entries = match tokio::fs::read_dir(self.temp_dir()).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut removed = 0;
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_file() {
                tokio::fs::remove_file(entry.path()).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Unlinks every file queued in `annotation_purge_files` and drops its row; answers how many went. A file already
    /// gone counts as unlinked, so a retry is harmless. A file that cannot be unlinked is logged and keeps its row for
    /// the next drain. Refuses inside a transaction: the rows that queued the files must have committed.
    pub async fn drain_purged(&self) -> laravel::Result<usize> {
        if crate::locks::in_transaction() {
            return Err(laravel::Error::msg(
                "annotation screenshot files are unlinked only after their transaction commits",
            ));
        }
        let keys = crate::db::sql(
            "SELECT storage_key FROM annotation_purge_files ORDER BY created_at, storage_key",
        )?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get::<String>(0))
        .collect::<laravel::Result<Vec<_>>>()?;
        let mut drained = 0;
        for key in keys {
            if let Err(e) = self.unlink(&key).await {
                tracing::warn!(storage_key = %key, err = %e, "unlink purged annotation screenshot");
                continue;
            }
            crate::db::sql("DELETE FROM annotation_purge_files WHERE storage_key = ?1")?
                .bind(&key)
                .delete()
                .await?;
            drained += 1;
        }
        Ok(drained)
    }

    /// Removes the file `storage_key` names, and its annotation's directory once empty. A missing file is no error.
    async fn unlink(&self, storage_key: &str) -> io::Result<()> {
        let relative = Path::new(storage_key);
        if !relative
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the storage key leaves the store's directory",
            ));
        }
        let path = self.root.join(relative);
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(dir) = path.parent()
            && dir != self.root
        {
            // Only an empty directory goes; anything else in it stays.
            let _ = tokio::fs::remove_dir(dir).await;
        }
        Ok(())
    }

    /// Streams `body` into a temp file and checks it as a `declared` screenshot. Nothing is published: see
    /// [`Self::attach`].
    pub async fn ingest<S, B, E>(&self, declared: Mime, body: S) -> Result<Staged, IngestError>
    where
        S: Stream<Item = Result<B, E>>,
        B: AsRef<[u8]>,
        E: std::fmt::Display,
    {
        let dir = self.temp_dir();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(IngestError::Store)?;
        let (file, temp) = tempfile::Builder::new()
            .prefix("upload-")
            .tempfile_in(&dir)
            .map_err(IngestError::Store)?
            .into_parts();
        // From here `temp` removes the file on every return and when this future is dropped.
        let mut file = tokio::fs::File::from_std(file);
        let mut body = std::pin::pin!(body);
        let mut tally = Tally::default();
        let mut head = Vec::new();
        let mut reader = header::Reader::default();
        let mut header: Option<Header> = None;
        let mut tail = Vec::with_capacity(2 * header::IEND.len());
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| IngestError::Read(e.to_string()))?;
            let chunk = chunk.as_ref();
            if chunk.is_empty() {
                continue;
            }
            tally.take(chunk)?;
            if header.is_none() {
                let room = HEADER_WINDOW - head.len();
                head.extend_from_slice(&chunk[..chunk.len().min(room)]);
                header = read_header(&mut reader, &head, declared)?;
                if header.is_some() {
                    head = Vec::new();
                }
            }
            tail.extend_from_slice(&chunk[chunk.len().saturating_sub(header::IEND.len())..]);
            let keep = tail.len().saturating_sub(header::IEND.len());
            tail.drain(..keep);
            file.write_all(chunk).await.map_err(IngestError::Store)?;
        }
        if tally.bytes == 0 {
            return Err(IngestError::Empty);
        }
        let Some(header) = header else {
            return Err(IngestError::Truncated);
        };
        if !header.trailer.holds(tally.bytes, &tail) {
            return Err(IngestError::Truncated);
        }
        file.flush().await.map_err(IngestError::Store)?;
        file.sync_all().await.map_err(IngestError::Store)?;
        Ok(Staged {
            temp,
            sha256: HEXLOWER.encode(&tally.hash.finalize()),
            bytes: tally.bytes,
            mime: header.mime,
            width: header.width,
            height: header.height,
        })
    }

    /// Publishes `staged` as the screenshot of annotation `annotation_id`, for `owner`. See the module docs.
    pub async fn attach(
        &self,
        annotation_id: i64,
        owner: &Owner,
        staged: Staged,
        now: DateTime<Utc>,
    ) -> laravel::Result<Attach> {
        self.attach_admitted(annotation_id, owner, staged, now, async || Ok(()))
            .await
    }

    /// [`Self::attach`] once `admit` passes, first thing in the same transaction, so the caller's own access checks
    /// and the publish see one state of the records. An error from `admit` publishes nothing and is returned.
    pub async fn attach_admitted(
        &self,
        annotation_id: i64,
        owner: &Owner,
        staged: Staged,
        now: DateTime<Utc>,
        admit: impl AsyncFnOnce() -> laravel::Result<()>,
    ) -> laravel::Result<Attach> {
        // Unique per upload, so a losing concurrent upload of the same bytes never names the winner's file.
        let storage_key = format!(
            "{annotation_id}/{}.{}",
            uuid::Uuid::new_v4().simple(),
            staged.mime.extension()
        );
        let target = self.root.join(&storage_key);
        let asset = Asset {
            annotation_id,
            storage_key,
            sha256: staged.sha256.clone(),
            bytes: staged.bytes,
            mime: staged.mime,
            width: staged.width,
            height: staged.height,
            created_at: now,
        };
        let published = std::sync::atomic::AtomicBool::new(false);
        let answer = crate::db::transaction(async |_| {
            admit().await?;
            match annotation_assets::standing(annotation_id, owner).await? {
                Standing::Owned => {}
                // Before the replay below: an archived Task takes no screenshot, not even the same bytes again.
                Standing::Archived => return Ok(Attach::Archived),
                Standing::Removed => return Ok(Attach::Removed),
                Standing::NotFound => return Ok(Attach::NotFound),
            }
            if let Some(stored) = annotation_assets::get(annotation_id, owner).await? {
                return Ok(if stored.sha256 == staged.sha256 {
                    Attach::Replayed(stored)
                } else {
                    Attach::Conflict
                });
            }
            published.store(true, std::sync::atomic::Ordering::Relaxed);
            publish(staged.temp, target.clone())
                .await
                .map_err(|e| laravel::Error::msg(format!("publish annotation screenshot: {e}")))?;
            annotation_assets::insert(&asset).await?;
            crate::db::annotations::record_owner_change(annotation_id, now).await?;
            Ok(Attach::Created(asset))
        })
        .await;
        if answer.is_err() && published.load(std::sync::atomic::Ordering::Relaxed) {
            // The row was not committed: the file it would have named goes too.
            discard(&target).await;
        }
        answer
    }

    /// The screenshot of annotation `annotation_id` with its file open for reading, if `owner` owns the annotation.
    pub async fn open(&self, annotation_id: i64, owner: &Owner) -> laravel::Result<Fetch> {
        let Some(asset) = annotation_assets::get(annotation_id, owner).await? else {
            return Ok(Fetch::NotFound);
        };
        let path = self.root.join(&asset.storage_key);
        let file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Fetch::Unavailable(asset)),
            Err(e) => {
                return Err(laravel::Error::msg(format!(
                    "open annotation screenshot: {e}"
                )));
            }
        };
        let len = file
            .metadata()
            .await
            .map_err(|e| laravel::Error::msg(format!("read annotation screenshot: {e}")))?
            .len();
        if len != asset.bytes {
            tracing::warn!(
                annotation_id,
                stored = asset.bytes,
                found = len,
                "annotation screenshot file is not its recorded size"
            );
            return Ok(Fetch::Unavailable(asset));
        }
        Ok(Fetch::Found { asset, file })
    }
}

/// The header of `head`, once there is one. `reader` has read every shorter `head` of this upload.
fn read_header(
    reader: &mut header::Reader,
    head: &[u8],
    declared: Mime,
) -> Result<Option<Header>, IngestError> {
    // The signature alone tells a mismatch, before the whole header is in.
    match header::magic(head) {
        Ok(actual) if actual != declared => {
            return Err(IngestError::Mismatch { declared, actual });
        }
        Err(Sniff::Unrecognized) => return Err(IngestError::Unrecognized),
        _ => {}
    }
    match reader.read(head) {
        Ok(Some(header)) => Ok(Some(header)),
        // The header would end past the window: refused now, without reading the rest of it.
        Ok(None) if reader.need() > HEADER_WINDOW => Err(IngestError::Malformed(
            declared,
            "no frame header in the first MiB",
        )),
        Ok(None) => Ok(None),
        Err(Sniff::NeedMore { .. } | Sniff::Unrecognized) => Err(IngestError::Unrecognized),
        Err(Sniff::Malformed(mime, why)) => Err(IngestError::Malformed(mime, why)),
    }
}

/// Renames the temp file to `target` and makes the rename durable. On failure the temp file is removed.
async fn publish(temp: tempfile::TempPath, target: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        let dir = target
            .parent()
            .ok_or_else(|| io::Error::other("the screenshot path has no directory"))?;
        std::fs::create_dir_all(dir)?;
        temp.persist(&target).map_err(|e| e.error)?;
        #[cfg(unix)]
        {
            std::fs::File::open(dir)?.sync_all()?;
            if let Some(root) = dir.parent() {
                std::fs::File::open(root)?.sync_all()?;
            }
        }
        Ok(())
    })
    .await
    .map_err(io::Error::other)?
}

async fn discard(path: &Path) {
    if let Err(e) = tokio::fs::remove_file(path).await
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), err = %e, "remove unpublished annotation screenshot");
    }
}

#[cfg(test)]
mod tests;
