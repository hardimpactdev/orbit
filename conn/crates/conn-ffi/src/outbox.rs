//! Replies on their way to the server, kept on the device (`conn_cache::outbox`).
//!
//! A reply is saved in the pairing's device database, with private copies of its files in the
//! pairing's cache folder, before `submit_composer` returns; only then does the app clear the
//! composer. A background task sends each thread's replies in order whenever the connection is
//! up, uploads their files, retries unanswered dispatches with the same ids and records refusals.
//! Each snapshot lists the thread's replies still on their way ([`FfiOutboxRow`]) under the
//! queue; the thread's own row for a message ends its entry, even before the dispatch's answer.
//!
//! Nothing here logs a message's text or a file's name.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use conn_cache::{Outbox, OutboxEntry, OutboxFile, OutboxState};
use conn_client::Connection;
use tokio::sync::{Notify, mpsc, watch};

use crate::types::{FfiAttachment, FfiConnectionStatus, FfiThreadSnapshot, FfiTimelineEntry};

/// How long one dispatch waits for the server before it counts as unanswered.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// Retry a failed database read even if no new message arrives.
const READ_RETRY: Duration = Duration::from_secs(30);

/// Where a reply on its way is, as its row says it.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum, serde::Serialize, serde::Deserialize,
)]
pub enum FfiOutboxState {
    /// Saved on this device; the server is away.
    Waiting,
    /// Going to the server now.
    Sending,
    /// No answer yet: it goes again on its own, with the same ids.
    Retrying,
    /// The server took it; the thread's row for it is on its way.
    Queued,
    /// It cannot go as written: the server refused it or a file is gone.
    Failed,
}

/// One reply on its way, under the thread's queue.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiOutboxRow {
    pub message_id: String,
    pub text: String,
    /// Its files: `pending:<message id>:<index>` until uploaded.
    pub attachments: Vec<FfiAttachment>,
    pub created_at: String,
    pub state: FfiOutboxState,
    /// Why it failed or retries; never the message text.
    pub detail: Option<String>,
    /// Edit and Remove apply: the server has not got it.
    pub editable: bool,
}

/// The id of a file in a pending row, so the app can show its local copy until it is uploaded.
pub(crate) fn pending_attachment_id(message_id: &str, index: usize) -> String {
    format!("pending:{message_id}:{index}")
}

fn is_image(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// The row of `entry`; `connected` tells waiting from sending.
pub(crate) fn row_of(entry: &OutboxEntry, connected: bool, delivering: bool) -> FfiOutboxRow {
    let state = match entry.state {
        OutboxState::Pending | OutboxState::Sending | OutboxState::Retrying if !connected => {
            FfiOutboxState::Waiting
        }
        OutboxState::Pending | OutboxState::Sending => FfiOutboxState::Sending,
        OutboxState::Retrying => FfiOutboxState::Retrying,
        OutboxState::Accepted => FfiOutboxState::Queued,
        OutboxState::Rejected => FfiOutboxState::Failed,
    };
    let attachments = entry
        .files
        .iter()
        .enumerate()
        .map(|(index, file)| match file {
            OutboxFile::Uploaded { attachment } => {
                conn_contract::from_json::<conn_contract::ChatAttachment>(attachment.clone())
                    .map(|a| FfiAttachment::from(&a))
                    .unwrap_or_else(|_| FfiAttachment {
                        id: pending_attachment_id(&entry.message_id, index),
                        name: String::new(),
                        mime_type: String::new(),
                        size_bytes: 0,
                        is_image: false,
                    })
            }
            OutboxFile::Local {
                name,
                mime_type,
                size_bytes,
                ..
            } => FfiAttachment {
                id: pending_attachment_id(&entry.message_id, index),
                name: name.clone(),
                mime_type: mime_type.clone(),
                size_bytes: *size_bytes,
                is_image: is_image(mime_type),
            },
        })
        .collect();
    FfiOutboxRow {
        message_id: entry.message_id.clone(),
        text: entry.text.clone(),
        attachments,
        created_at: iso_from_epoch_ms(entry.created_at),
        state,
        detail: entry.error.clone(),
        editable: entry.editable() && !delivering,
    }
}

/// The thread's rows on their way, by thread.
pub(crate) fn rows_by_thread(
    entries: &[OutboxEntry],
    connected: bool,
    delivering: &HashSet<String>,
) -> HashMap<String, Vec<FfiOutboxRow>> {
    let mut rows: HashMap<String, Vec<FfiOutboxRow>> = HashMap::new();
    for entry in entries {
        rows.entry(entry.thread_id.clone())
            .or_default()
            .push(row_of(
                entry,
                connected,
                delivering.contains(&entry.message_id),
            ));
    }
    rows
}

/// Whether the thread's own rows show `message_id`: its sent or queued message.
fn echoed_in(message_id: &str, entries: &[FfiTimelineEntry]) -> bool {
    let item = format!("turn-item:{message_id}");
    entries.iter().rev().any(|entry| match entry {
        FfiTimelineEntry::User { id, .. } => *id == item,
        FfiTimelineEntry::QueuedUser {
            id, message_id: m, ..
        } => *id == item || m == message_id,
        _ => false,
    })
}

/// Lists the thread's replies still on their way under the snapshot, and returns the message ids
/// whose own rows the snapshot already shows: their entries are done. After a full snapshot
/// (`superseded`), an accepted reply it lacks is done too.
pub(crate) fn apply(
    snapshot: &mut FfiThreadSnapshot,
    rows: &[FfiOutboxRow],
    superseded: bool,
) -> Vec<String> {
    let mut echoed = Vec::new();
    snapshot.outbox = rows
        .iter()
        .filter(|row| {
            let shown = echoed_in(&row.message_id, &snapshot.entries)
                || (superseded && row.state == FfiOutboxState::Queued);
            if shown {
                echoed.push(row.message_id.clone());
            }
            !shown
        })
        .cloned()
        .collect();
    echoed
}

/// `ms` (Unix) as UTC ISO-8601 with milliseconds, as the server writes `createdAt`.
pub(crate) fn iso_from_epoch_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

/// Copies the picked files into the outbox's own folder for `message_id`, so they outlive the
/// picker's temporary copies and a restart. The folder is inside the app's container.
///
/// # Errors
/// Returns the filesystem error; the caller then keeps the draft.
pub(crate) fn keep_files(
    files_dir: &Path,
    message_id: &str,
    files: &[crate::composer::FfiComposerFile],
) -> std::io::Result<Vec<OutboxFile>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let dir = files_dir.join(message_id);
    std::fs::create_dir_all(&dir)?;
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let kept = dir.join(index.to_string());
            std::fs::copy(&file.path, &kept)?;
            let size_bytes = std::fs::metadata(&kept)
                .ok()
                .and_then(|meta| i64::try_from(meta.len()).ok())
                .unwrap_or(0);
            Ok(OutboxFile::Local {
                path: kept.display().to_string(),
                name: file.name.clone(),
                mime_type: file.mime_type.clone(),
                size_bytes,
            })
        })
        .collect()
}

/// The message ids whose files are being copied while their row is not yet saved: the sweep
/// leaves their folders alone.
#[derive(Clone, Default)]
pub(crate) struct Saving(Arc<std::sync::Mutex<HashSet<String>>>);

impl Saving {
    /// Marks `message_id` as being saved until the returned guard drops.
    pub(crate) fn hold(&self, message_id: &str) -> SavingGuard {
        self.lock().insert(message_id.to_owned());
        SavingGuard {
            saving: self.clone(),
            message_id: message_id.to_owned(),
        }
    }

    fn snapshot(&self) -> HashSet<String> {
        self.lock().clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ends one [`Saving::hold`] after the row is saved or its folder removed.
pub(crate) struct SavingGuard {
    saving: Saving,
    message_id: String,
}

impl Drop for SavingGuard {
    fn drop(&mut self) {
        self.saving.lock().remove(&self.message_id);
    }
}

/// The folders under `files_dir`, read before anything that decides which may go.
fn file_folders(files_dir: &Path) -> Vec<String> {
    std::fs::read_dir(files_dir)
        .map(|dirs| {
            dirs.flatten()
                .filter_map(|dir| dir.file_name().to_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn local_folder<'a>(files_dir: &Path, path: &'a str) -> Option<&'a str> {
    let rest = Path::new(path).strip_prefix(files_dir).ok()?;
    let std::path::Component::Normal(folder) = rest.components().next()? else {
        return None;
    };
    folder.to_str()
}

fn attachment_meta(attachment: &conn_contract::ChatAttachment) -> (&str, &str, &str) {
    match attachment {
        conn_contract::ChatAttachment::Image(a) => (&a.id, &a.name, &a.mime_type),
        conn_contract::ChatAttachment::File(a) => (&a.id, &a.name, &a.mime_type),
        conn_contract::ChatAttachment::Unknown(a) => (&a.id, &a.name, &a.mime_type),
    }
}

#[derive(Clone)]
struct LocalSource {
    path: String,
    name: String,
    mime_type: String,
}

/// Transient eager-upload bindings keyed by durable local outbox file path.
///
/// Entries live only in memory: SQLite always holds [`OutboxFile::Local`] until delivery so
/// offline sends, disconnects after enqueue, restarts, and expired pending uploads always fall
/// back to uploading the durable local copy.
#[derive(Clone, Default)]
pub(crate) struct ReadyUploads(
    Arc<
        std::sync::Mutex<(
            u64,
            HashMap<String, (u64, conn_contract::ChatAttachment, SystemTime)>,
        )>,
    >,
);

impl ReadyUploads {
    pub(crate) fn bind(
        &self,
        path: String,
        attachment: conn_contract::ChatAttachment,
        uploaded_at: SystemTime,
    ) {
        let mut state = self.lock();
        state.0 = state.0.wrapping_add(1);
        let rev = state.0;
        state.1.insert(path, (rev, attachment, uploaded_at));
    }

    pub(crate) fn remove_many(&self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let mut state = self.lock();
        for path in paths {
            state.1.remove(path);
        }
    }

    fn get_fresh(&self, path: &str, now: SystemTime) -> Option<conn_contract::ChatAttachment> {
        let mut state = self.lock();
        let (_, attachment, uploaded_at) = state.1.get(path)?;
        if conn_client::uploads::is_stale(*uploaded_at, now) {
            state.1.remove(path);
            return None;
        }
        Some(attachment.clone())
    }

    fn snapshot(&self) -> HashMap<String, u64> {
        self.lock()
            .1
            .iter()
            .map(|(path, (rev, _, _))| (path.clone(), *rev))
            .collect()
    }

    fn prune(
        &self,
        files_dir: &Path,
        candidates: &HashMap<String, u64>,
        saving: &HashSet<String>,
        entries: &[OutboxEntry],
        now: SystemTime,
    ) {
        let live: HashSet<&str> = entries
            .iter()
            .flat_map(|entry| entry.files.iter())
            .filter_map(|file| match file {
                OutboxFile::Local { path, .. } => Some(path.as_str()),
                OutboxFile::Uploaded { .. } => None,
            })
            .collect();
        self.lock().1.retain(|path, (rev, _, uploaded_at)| {
            !conn_client::uploads::is_stale(*uploaded_at, now)
                && (candidates.get(path) != Some(rev)
                    || live.contains(path.as_str())
                    || local_folder(files_dir, path).is_some_and(|folder| saving.contains(folder)))
        });
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<
        '_,
        (
            u64,
            HashMap<String, (u64, conn_contract::ChatAttachment, SystemTime)>,
        ),
    > {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    fn shift_back(&self, by: Duration) {
        for (_, _, uploaded_at) in self.lock().1.values_mut() {
            *uploaded_at = uploaded_at
                .checked_sub(by)
                .unwrap_or(SystemTime::UNIX_EPOCH);
        }
    }
}

/// Transient `attachment_id -> LocalSource` map recorded when [`Wire::upload`] finishes or reuses
/// an upload, so retries after an interrupted dispatch whose pending upload expired can re-upload
/// the exact local file even if `edit_outbox` dropped siblings or renamed `message_id`.
#[derive(Clone, Default)]
struct UploadedSources(Arc<std::sync::Mutex<(u64, HashMap<String, (u64, LocalSource)>)>>);

impl UploadedSources {
    fn record(&self, attachment: &conn_contract::ChatAttachment, source: LocalSource) {
        let (id, _, _) = attachment_meta(attachment);
        let mut state = self.lock();
        state.0 = state.0.wrapping_add(1);
        let rev = state.0;
        state.1.insert(id.to_owned(), (rev, source));
    }

    fn get(&self, id: &str) -> Option<LocalSource> {
        self.lock().1.get(id).map(|(_, source)| source.clone())
    }

    fn snapshot(&self) -> HashMap<String, u64> {
        self.lock()
            .1
            .iter()
            .map(|(id, (rev, _))| (id.clone(), *rev))
            .collect()
    }

    fn prune(
        &self,
        files_dir: &Path,
        candidates: &HashMap<String, u64>,
        saving: &HashSet<String>,
        entries: &[OutboxEntry],
    ) {
        let live = live_folders(files_dir, entries);
        self.lock().1.retain(|id, (rev, source)| {
            candidates.get(id) != Some(rev)
                || local_folder(files_dir, &source.path)
                    .is_some_and(|folder| live.contains(folder) || saving.contains(folder))
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (u64, HashMap<String, (u64, LocalSource)>)> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn live_folders<'a>(files_dir: &Path, entries: &'a [OutboxEntry]) -> HashSet<&'a str> {
    let mut live: HashSet<&str> = entries.iter().map(|e| e.message_id.as_str()).collect();
    for entry in entries {
        for file in &entry.files {
            if let OutboxFile::Local { path, .. } = file
                && let Some(folder) = local_folder(files_dir, path)
            {
                live.insert(folder);
            }
        }
    }
    live
}

/// Deletes the kept files of messages no longer on their way. `folders` must be read before
/// `saving` and `entries`: a reply holds its id in `saving` from before its folder exists until
/// after its row is saved, so a folder read here is either held or listed. A folder stays while
/// any entry's file points into it, so an edit that gives a message new ids keeps its files.
fn sweep_files(
    files_dir: &Path,
    folders: &[String],
    saving: &HashSet<String>,
    entries: &[OutboxEntry],
) {
    let live = live_folders(files_dir, entries);
    for folder in folders {
        if !live.contains(folder.as_str()) && !saving.contains(folder) {
            let _ = std::fs::remove_dir_all(files_dir.join(folder));
        }
    }
}

/// Lists the outbox and sweeps the files and transient upload bindings no entry needs. `None`
/// when the list would not read: then nothing is deleted.
async fn list_and_sweep(
    outbox: &Outbox,
    files_dir: &Path,
    saving: &Saving,
    ready_uploads: &ReadyUploads,
    uploaded_sources: &UploadedSources,
) -> Option<Vec<OutboxEntry>> {
    // Snapshot candidate folders and transient upload bindings BEFORE `saving` and `outbox.list()`
    // so bindings inserted concurrently while `outbox.list().await` is in flight are never pruned
    // against a stale `saving`/`entries` view.
    let folders = file_folders(files_dir);
    let ready_candidates = ready_uploads.snapshot();
    let source_candidates = uploaded_sources.snapshot();
    let held = saving.snapshot();
    match outbox.list().await {
        Ok(entries) => {
            sweep_files(files_dir, &folders, &held, &entries);
            ready_uploads.prune(
                files_dir,
                &ready_candidates,
                &held,
                &entries,
                SystemTime::now(),
            );
            uploaded_sources.prune(files_dir, &source_candidates, &held, &entries);
            Some(entries)
        }
        Err(err) => {
            eprintln!("conn-ffi: outbox read failed: {err}");
            None
        }
    }
}

/// How long the delivery task sleeps when nothing wakes it: until the next retry falls due.
/// A retry that is already due waits for a wake instead: offline, the connection's change wakes
/// the task; online, this pass already started every due head that could go, and the rest wait
/// on a delivery ending, a nudge or an echo.
fn idle_wait(next_retry_at: Option<i64>, now: i64, connected: bool) -> Option<Duration> {
    next_retry_at
        .filter(|&at| connected && at > now)
        .map(|at| Duration::from_millis(at.abs_diff(now)))
}

async fn upload_local_file(
    uploads: &conn_client::uploads::Uploads,
    path: &str,
    name: String,
    mime_type: String,
) -> Result<conn_contract::ChatAttachment, conn_cache::UploadFailure> {
    if std::fs::metadata(path).is_err() {
        return Err(conn_cache::UploadFailure::Unavailable(
            "the file is no longer on this device".to_owned(),
        ));
    }
    let id = format!("outbox:{path}");
    let local = conn_client::uploads::LocalFile {
        source: conn_client::uploads::FileSource::Path(PathBuf::from(path)),
        name,
        mime_type,
    };
    match uploads.ready(vec![(id.clone(), local)]).await {
        Ok(mut ready) if !ready.is_empty() => {
            uploads.forget(&[id]);
            Ok(ready.remove(0).attachment)
        }
        Ok(_) => Err(conn_cache::UploadFailure::Transient(
            "no upload came back".to_owned(),
        )),
        Err(reason) => {
            uploads.forget(&[id]);
            Err(if std::fs::metadata(path).is_err() {
                conn_cache::UploadFailure::Unavailable(reason)
            } else {
                conn_cache::UploadFailure::Transient(reason)
            })
        }
    }
}

/// Matches the server's `AttachmentStore::claim` refusal when a pending upload expired or was
/// removed (returned after the server's receipt check and before any refusal receipt is written).
fn is_expired_attachment_rpc(err: &conn_client::ClientError) -> bool {
    matches!(err, conn_client::ClientError::Rpc(_))
        && conn_client::commands::format_client_error(err)
            .contains("attachment not found (removed or expired)")
}

fn exact_indexed_folder(files_dir: &Path, message_id: &str, count: usize) -> Option<PathBuf> {
    let dir = files_dir.join(message_id);
    let mut found = 0_usize;
    for entry in std::fs::read_dir(&dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let text = name.to_str()?;
        let index: usize = text.parse().ok()?;
        if index >= count || text != index.to_string() || !entry.path().is_file() {
            return None;
        }
        found += 1;
    }
    (found == count).then_some(dir)
}

fn resolve_local_sources(
    files_dir: &Path,
    sources: &UploadedSources,
    message_id: &str,
    attachments: &[conn_contract::ChatAttachment],
) -> Option<Vec<LocalSource>> {
    if let Some(exact) = attachments
        .iter()
        .map(|attachment| {
            let (id, _, _) = attachment_meta(attachment);
            sources
                .get(id)
                .filter(|source| Path::new(&source.path).is_file())
        })
        .collect::<Option<Vec<_>>>()
    {
        return Some(exact);
    }
    // After a restart `UploadedSources` is empty; only map by slot index when the folder contains
    // the exact `0..len` set (no sibling dropped by `edit_outbox` and no renamed `message_id`).
    let dir = exact_indexed_folder(files_dir, message_id, attachments.len())?;
    Some(
        attachments
            .iter()
            .enumerate()
            .map(|(index, attachment)| {
                let (_, name, mime_type) = attachment_meta(attachment);
                LocalSource {
                    path: dir.join(index.to_string()).display().to_string(),
                    name: name.to_owned(),
                    mime_type: mime_type.to_owned(),
                }
            })
            .collect(),
    )
}

/// The connection's side of a delivery.
struct Wire {
    connection: Connection,
    uploads: conn_client::uploads::Uploads,
    outbox: Outbox,
    files_dir: PathBuf,
    ready_uploads: ReadyUploads,
    uploaded_sources: UploadedSources,
}

impl conn_cache::Transport for Wire {
    fn dispatch(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> impl std::future::Future<Output = Result<serde_json::Value, conn_client::ClientError>> + Send
    {
        let connection = self.connection.clone();
        let uploads = self.uploads.clone();
        let outbox = self.outbox.clone();
        let files_dir = self.files_dir.clone();
        let uploaded_sources = self.uploaded_sources.clone();
        async move {
            // Try the original command first so a prior attempt that already committed replays
            // from the server's `commandId` receipt without re-uploading or duplicating.
            let err = match connection.dispatch_command(command.clone()).await {
                Ok(ok) => return Ok(ok),
                Err(err) => err,
            };
            if !is_expired_attachment_rpc(&err) {
                return Err(err);
            }
            let conn_contract::OrchestrationV2Command::MessageDispatch(mut msg) = command else {
                return Err(err);
            };
            if msg.attachments.is_empty() {
                return Err(err);
            }
            let Some(sources) = resolve_local_sources(
                &files_dir,
                &uploaded_sources,
                &msg.message_id,
                &msg.attachments,
            ) else {
                return Err(err);
            };
            let mut refreshed = Vec::with_capacity(sources.len());
            let mut files = Vec::with_capacity(sources.len());
            for source in sources {
                match upload_local_file(
                    &uploads,
                    &source.path,
                    source.name.clone(),
                    source.mime_type.clone(),
                )
                .await
                {
                    Ok(attachment) => {
                        uploaded_sources.record(&attachment, source);
                        files.push(OutboxFile::Uploaded {
                            attachment: conn_contract::to_json(&attachment),
                        });
                        refreshed.push(attachment);
                    }
                    Err(conn_cache::UploadFailure::Transient(reason)) => {
                        return Err(conn_client::ClientError::Connection(reason));
                    }
                    Err(conn_cache::UploadFailure::Unavailable(_)) => return Err(err),
                }
            }
            let _ = outbox.set_uploaded(&msg.message_id, &files).await;
            msg.attachments = refreshed;
            connection
                .dispatch_command(conn_contract::OrchestrationV2Command::MessageDispatch(msg))
                .await
        }
    }

    fn upload(
        &self,
        file: &OutboxFile,
    ) -> impl std::future::Future<
        Output = Result<conn_contract::ChatAttachment, conn_cache::UploadFailure>,
    > + Send {
        let uploads = self.uploads.clone();
        let ready_uploads = self.ready_uploads.clone();
        let uploaded_sources = self.uploaded_sources.clone();
        let file = file.clone();
        async move {
            let OutboxFile::Local {
                path,
                name,
                mime_type,
                ..
            } = file
            else {
                return Err(conn_cache::UploadFailure::Unavailable(
                    "not a local file".to_owned(),
                ));
            };
            let attachment = match ready_uploads.get_fresh(&path, SystemTime::now()) {
                Some(attachment) => attachment,
                None => upload_local_file(&uploads, &path, name.clone(), mime_type.clone()).await?,
            };
            uploaded_sources.record(
                &attachment,
                LocalSource {
                    path,
                    name,
                    mime_type,
                },
            );
            Ok(attachment)
        }
    }
}

/// The pairing's outbox and its delivery task.
#[derive(Clone)]
pub(crate) struct Durable {
    pub(crate) outbox: Outbox,
    pub(crate) files_dir: PathBuf,
    pub(crate) nudge: Arc<Notify>,
    /// Replies whose files are copied but whose row is not saved yet.
    pub(crate) saving: Saving,
    /// Transient eager uploads keyed by durable local file path, reused on delivery while fresh.
    pub(crate) ready_uploads: ReadyUploads,
}

/// What the delivery task shows: every entry's row, by thread.
pub(crate) type RowsTx = mpsc::UnboundedSender<HashMap<String, Vec<FfiOutboxRow>>>;

/// The live state the delivery task reads for each send.
pub(crate) struct Live {
    pub(crate) connection: Connection,
    pub(crate) uploads: conn_client::uploads::Uploads,
    pub(crate) status: watch::Receiver<FfiConnectionStatus>,
    pub(crate) disconnected: Arc<AtomicBool>,
    pub(crate) turn: Arc<dyn Fn(&str) -> conn_cache::TurnState + Send + Sync>,
    pub(crate) rows: RowsTx,
    /// Message ids the thread's own rows show, from the pump.
    pub(crate) echoed: mpsc::UnboundedReceiver<(String, Vec<String>)>,
}

/// Runs the delivery task until the connection's owner goes away: recovers what an earlier
/// process left mid-send, then sends what can go whenever nudged, connected or a retry is due.
pub(crate) async fn run(durable: Durable, mut live: Live) {
    let Durable {
        outbox,
        files_dir,
        nudge,
        saving,
        ready_uploads,
    } = durable;
    if let Err(err) = outbox.recover().await {
        eprintln!("conn-ffi: outbox recovery failed: {err}");
    }
    let uploaded_sources = UploadedSources::default();
    let wire = Arc::new(Wire {
        connection: live.connection.clone(),
        uploads: live.uploads.clone(),
        outbox: outbox.clone(),
        files_dir: files_dir.clone(),
        ready_uploads: ready_uploads.clone(),
        uploaded_sources: uploaded_sources.clone(),
    });
    let mut delivering: HashSet<String> = HashSet::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<String>();
    loop {
        if live.disconnected.load(Ordering::Acquire) || live.status.has_changed().is_err() {
            return;
        }
        let connected = matches!(*live.status.borrow(), FfiConnectionStatus::Connected);
        let now = now_ms();
        let mut read_failed = false;
        if connected {
            match outbox.ready(now, |_| true).await {
                Ok(ready) => {
                    for entry in ready {
                        if !delivering.insert(entry.message_id.clone()) {
                            continue;
                        }
                        let (outbox, wire, done) = (outbox.clone(), wire.clone(), done_tx.clone());
                        let turn = (live.turn)(&entry.thread_id);
                        tokio::spawn(async move {
                            if let Err(err) = conn_cache::deliver(
                                &outbox,
                                &entry.message_id,
                                &turn,
                                wire.as_ref(),
                                SEND_TIMEOUT,
                            )
                            .await
                            {
                                eprintln!("conn-ffi: outbox delivery failed: {err}");
                            }
                            let _ = done.send(entry.message_id);
                        });
                    }
                }
                Err(err) => {
                    read_failed = true;
                    eprintln!("conn-ffi: outbox read failed: {err}");
                }
            }
        }
        // A failed read keeps the rows shown last time and deletes no files.
        if let Some(entries) = list_and_sweep(
            &outbox,
            &files_dir,
            &saving,
            &ready_uploads,
            &uploaded_sources,
        )
        .await
            && live
                .rows
                .send(rows_by_thread(&entries, connected, &delivering))
                .is_err()
        {
            return;
        }
        let wait = match outbox.next_retry_at().await {
            Ok(at) if !read_failed => idle_wait(at, now, connected),
            _ => Some(READ_RETRY),
        };
        tokio::select! {
            () = nudge.notified() => {}
            changed = live.status.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            Some(done) = done_rx.recv() => {
                delivering.remove(&done);
            }
            Some((thread, ids)) = live.echoed.recv() => {
                if let Err(err) = outbox.reconcile(&thread, ids.iter().map(String::as_str)).await {
                    eprintln!("conn-ffi: outbox reconcile failed: {err}");
                }
            }
            () = async {
                match wait {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn entry(message_id: &str, state: OutboxState) -> OutboxEntry {
        OutboxEntry {
            position: 1,
            scope: conn_cache::OutboxScope::new("a", "e"),
            thread_id: "t".to_owned(),
            command_id: "c".to_owned(),
            message_id: message_id.to_owned(),
            text: format!("text {message_id}"),
            files: vec![OutboxFile::Local {
                path: "/nowhere".to_owned(),
                name: "shot.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 10,
            }],
            intent: conn_cache::SendIntent::Auto,
            state,
            dispatched: state != OutboxState::Pending,
            attempts: 0,
            error: None,
            retry_at: 0,
            created_at: 1_795_046_400_123,
            updated_at: 0,
        }
    }

    fn snapshot(entries: Vec<FfiTimelineEntry>) -> FfiThreadSnapshot {
        let mut snap = crate::coalesce::tests::thread_snap("t", "", false);
        snap.entries = entries;
        snap
    }

    fn user(id: &str) -> FfiTimelineEntry {
        FfiTimelineEntry::User {
            id: id.to_owned(),
            text: "echo".to_owned(),
            created_at: None,
            created_by_agent: false,
            is_steer: false,
            run_id: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn formats_epoch_ms_like_the_server() {
        assert_eq!(iso_from_epoch_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_from_epoch_ms(1_795_046_400_123),
            "2026-11-19T00:00:00.123Z"
        );
    }

    #[test]
    fn rows_say_where_each_reply_is_and_only_unsent_ones_change() {
        let none = HashSet::new();
        for (state, connected, shown, editable) in [
            (OutboxState::Pending, false, FfiOutboxState::Waiting, true),
            (OutboxState::Pending, true, FfiOutboxState::Sending, true),
            (OutboxState::Retrying, true, FfiOutboxState::Retrying, false),
            (OutboxState::Retrying, false, FfiOutboxState::Waiting, false),
            (OutboxState::Accepted, true, FfiOutboxState::Queued, false),
            (OutboxState::Rejected, true, FfiOutboxState::Failed, true),
        ] {
            let rows = rows_by_thread(&[entry("m", state)], connected, &none);
            let row = &rows["t"][0];
            assert_eq!(row.state, shown, "{state:?}");
            assert_eq!(row.editable, editable, "{state:?}");
            assert_eq!(row.attachments[0].id, "pending:m:0");
            assert!(row.attachments[0].is_image);
        }
        let busy: HashSet<String> = ["m".to_owned()].into();
        assert!(!rows_by_thread(&[entry("m", OutboxState::Pending)], true, &busy)["t"][0].editable);
    }

    #[test]
    fn the_threads_row_replaces_the_outbox_row() {
        let rows = rows_by_thread(&[entry("m1", OutboxState::Sending)], true, &HashSet::new());
        let mut before = snapshot(vec![user("turn-item:older")]);
        assert!(apply(&mut before, &rows["t"], false).is_empty());
        assert_eq!(before.outbox.len(), 1, "listed under the queue");
        assert_eq!(before.entries.len(), 1, "no extra bubble in the feed");

        let mut echoed = snapshot(vec![user("turn-item:older"), user("turn-item:m1")]);
        assert_eq!(apply(&mut echoed, &rows["t"], false), ["m1"]);
        assert!(echoed.outbox.is_empty(), "exactly one row for the message");
    }

    #[test]
    fn a_queued_echo_matches_by_message_id() {
        let rows = rows_by_thread(&[entry("m2", OutboxState::Accepted)], true, &HashSet::new());
        let mut snap = snapshot(vec![FfiTimelineEntry::QueuedUser {
            id: "turn-item:server-chosen".to_owned(),
            run_id: "run-2".to_owned(),
            message_id: "m2".to_owned(),
            text: "text".to_owned(),
            created_at: String::new(),
            created_by_agent: false,
            attachments: Vec::new(),
        }]);
        assert_eq!(apply(&mut snap, &rows["t"], false), ["m2"]);
        assert!(snap.outbox.is_empty());
    }

    #[test]
    fn an_accepted_reply_missing_from_a_later_full_snapshot_is_done() {
        let rows = rows_by_thread(
            &[
                entry("m3", OutboxState::Accepted),
                entry("m4", OutboxState::Retrying),
            ],
            true,
            &HashSet::new(),
        );
        let mut snap = snapshot(Vec::new());
        assert!(apply(&mut snap, &rows["t"], false).is_empty(), "not yet");
        assert_eq!(snap.outbox.len(), 2);
        let mut snap = snapshot(Vec::new());
        assert_eq!(apply(&mut snap, &rows["t"], true), ["m3"]);
        assert_eq!(snap.outbox.len(), 1, "an unsent reply stays");
    }

    #[test]
    fn kept_files_outlive_the_pickers_copy_and_are_swept_with_their_message() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let picked = dir.path().join("picked.png");
        std::fs::write(&picked, b"png").unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let kept = keep_files(
            &files_dir,
            "msg-1",
            &[crate::composer::FfiComposerFile {
                id: "f".to_owned(),
                path: picked.display().to_string(),
                name: "picked.png".to_owned(),
                mime_type: "image/png".to_owned(),
            }],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::remove_file(&picked).unwrap_or_else(|e| panic!("{e}"));
        let OutboxFile::Local {
            path, size_bytes, ..
        } = &kept[0]
        else {
            panic!("a local file");
        };
        assert_eq!(std::fs::read(path).unwrap_or_default(), b"png");
        assert_eq!(*size_bytes, 3);
        let none = HashSet::new();
        let folders = file_folders(&files_dir);
        sweep_files(
            &files_dir,
            &folders,
            &none,
            &[entry("msg-1", OutboxState::Pending)],
        );
        assert!(Path::new(path).exists(), "still on its way");
        sweep_files(&files_dir, &folders, &none, &[]);
        assert!(!Path::new(path).exists(), "gone with its message");
    }

    fn kept_file(files_dir: &Path, message_id: &str) -> OutboxFile {
        let dir = files_dir.join(message_id);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
        let path = dir.join("0");
        std::fs::write(&path, b"png").unwrap_or_else(|e| panic!("{e}"));
        OutboxFile::Local {
            path: path.display().to_string(),
            name: "shot.png".to_owned(),
            mime_type: "image/png".to_owned(),
            size_bytes: 3,
        }
    }

    /// The reviewer's race: the delivery task sweeps while a reply's files are copied and its
    /// row is not yet saved. The folder is held, so the row commits pointing at real files.
    #[test]
    fn a_sweep_while_a_reply_is_being_saved_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let saving = Saving::default();
        let guard = saving.hold("message-new");
        let file = kept_file(&files_dir, "message-new");
        // The sweep reads the folders, then who is saving, then the rows: none lists it yet.
        let folders = file_folders(&files_dir);
        sweep_files(&files_dir, &folders, &saving.snapshot(), &[]);
        let OutboxFile::Local { path, .. } = &file else {
            panic!("a local file");
        };
        assert!(
            Path::new(path).exists(),
            "a reply being saved keeps its files"
        );
        // Saved: the hold ends and the row lists it.
        drop(guard);
        let mut saved = entry("message-new", OutboxState::Pending);
        saved.files = vec![file.clone()];
        sweep_files(
            &files_dir,
            &file_folders(&files_dir),
            &saving.snapshot(),
            &[saved],
        );
        assert!(Path::new(path).exists(), "a saved reply keeps its files");
        // A folder neither held nor listed (an abandoned copy) still goes.
        sweep_files(
            &files_dir,
            &file_folders(&files_dir),
            &saving.snapshot(),
            &[],
        );
        assert!(!Path::new(path).exists());
    }

    /// An edit of a refused reply gives it new ids; its files stay in the old folder and must
    /// survive the sweep.
    #[test]
    fn a_reply_edited_to_new_ids_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let file = kept_file(&files_dir, "message-old");
        let mut edited = entry("message-renamed", OutboxState::Pending);
        edited.files = vec![file.clone()];
        sweep_files(
            &files_dir,
            &file_folders(&files_dir),
            &HashSet::new(),
            &[edited],
        );
        let OutboxFile::Local { path, .. } = &file else {
            panic!("a local file");
        };
        assert!(Path::new(path).exists());
    }

    /// A read error never looks like an empty outbox: nothing is deleted.
    #[test]
    fn a_failed_read_deletes_no_files() {
        let rt = tokio::runtime::Runtime::new().unwrap_or_else(|e| panic!("{e}"));
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
            let files_dir = dir.path().join("outbox-files");
            let outbox = Outbox::open(
                &dir.path().join("device.sqlite3"),
                conn_cache::OutboxScope::new("a", "e"),
            )
            .await
            .unwrap_or_else(|e| panic!("{e}"));
            let file = kept_file(&files_dir, "message-pending");
            let OutboxFile::Local { path, .. } = &file else {
                panic!("a local file");
            };
            outbox.close().await;
            assert!(
                list_and_sweep(
                    &outbox,
                    &files_dir,
                    &Saving::default(),
                    &ReadyUploads::default(),
                    &UploadedSources::default(),
                )
                .await
                .is_none()
            );
            assert!(Path::new(path).exists(), "kept through a failed read");
        });
    }

    /// Offline, a due retry waits for the connection instead of polling; online it waits for
    /// what is left to fall due.
    #[test]
    fn the_task_does_not_poll_for_a_due_retry() {
        let now = 1_000_000;
        assert_eq!(
            idle_wait(Some(0), now, false),
            None,
            "offline after a restart"
        );
        assert_eq!(
            idle_wait(Some(now + 5_000), now, false),
            None,
            "offline, later"
        );
        assert_eq!(
            idle_wait(Some(now - 1), now, true),
            None,
            "due and already started"
        );
        assert_eq!(
            idle_wait(Some(now + 2_000), now, true),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            idle_wait(Some(now + 120_000), now, true),
            Some(Duration::from_secs(120))
        );
        assert_eq!(idle_wait(None, now, true), None);
    }

    async fn serve_http_upload(tcp: tokio::net::TcpStream) {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        let mut http = BufReader::new(tcp);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            match http.read_line(&mut headers).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
        let content_len: usize = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = vec![0_u8; content_len];
        if http.read_exact(&mut body).await.is_err() {
            return;
        }
        let _ = http
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    }

    /// A fake Conn Server that keeps a receipt per `commandId`, and records what landed.
    pub(crate) mod fake {
        use std::sync::{Arc, Mutex};

        use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
        use futures::{SinkExt as _, StreamExt as _};
        use serde_json::json;
        use tokio::sync::{oneshot, watch};
        use tokio_tungstenite::tungstenite::Message;

        #[derive(Default)]
        pub(crate) struct Ledger {
            pub receipts: std::collections::HashSet<String>,
            pub dispatches: Vec<(String, String)>,
            pub posted: Vec<String>,
            pub sent_attachments: Vec<Vec<String>>,
            pub uploads: usize,
            pub expired_uploads: std::collections::HashSet<String>,
            pub drop_dispatches: bool,
            pub commit_before_drop: bool,
            pub dispatch_dropped: Option<oneshot::Sender<()>>,
            /// A voice call still holds the thread: a new message is refused and not recorded.
            pub in_call: bool,
        }

        async fn wait_stop(stop: &mut Option<watch::Receiver<bool>>) {
            match stop {
                Some(rx) => {
                    let _ = rx.wait_for(|&stopped| stopped).await;
                }
                None => std::future::pending::<()>().await,
            }
        }

        pub(super) async fn spawn() -> (url::Url, Arc<Mutex<Ledger>>) {
            let (url, ledger, _) = spawn_with(None, None).await;
            (url, ledger)
        }

        pub(crate) async fn spawn_with(
            config: Option<serde_json::Value>,
            mut stop: Option<watch::Receiver<bool>>,
        ) -> (url::Url, Arc<Mutex<Ledger>>, tokio::task::JoinHandle<()>) {
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
            let server = ledger.clone();
            let task = tokio::spawn(async move {
                loop {
                    let tcp = tokio::select! {
                        () = wait_stop(&mut stop) => break,
                        accepted = listener.accept() => match accepted {
                            Ok((tcp, _)) => tcp,
                            Err(_) => break,
                        },
                    };
                    let (ledger, config, mut ws_stop) =
                        (server.clone(), config.clone(), stop.clone());
                    tokio::spawn(async move {
                        let mut peek = [0_u8; 32];
                        if tcp
                            .peek(&mut peek)
                            .await
                            .is_ok_and(|n| peek[..n].starts_with(b"POST /upload "))
                        {
                            super::serve_http_upload(tcp).await;
                            return;
                        }
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        loop {
                            let text = tokio::select! {
                                () = wait_stop(&mut ws_stop) => break,
                                next = ws.next() => match next {
                                    Some(Ok(Message::Text(text))) => text,
                                    _ => break,
                                },
                            };
                            for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                                let answer = match frame {
                                    FromClient::Ping => Some(FromServer::Pong),
                                    FromClient::Request(req)
                                        if req.tag == "subscribeServerConfig" =>
                                    {
                                        config.as_ref().map(|cfg| FromServer::Chunk {
                                            request_id: req.id,
                                            values: vec![cfg.clone()],
                                        })
                                    }
                                    FromClient::Request(req)
                                        if req.tag == "attachments.createUploadUrl" =>
                                    {
                                        let mut ledger =
                                            ledger.lock().unwrap_or_else(|e| e.into_inner());
                                        ledger.uploads += 1;
                                        let id = format!("att-ready-{}", ledger.uploads);
                                        Some(FromServer::Exit {
                                            request_id: req.id,
                                            exit: Exit::success(json!({
                                                "attachmentId": id,
                                                "relativeUrl": "/upload",
                                                "expiresAt": 1_900_000_000_000_i64,
                                            })),
                                        })
                                    }
                                    FromClient::Request(req)
                                        if req.tag == "orchestration.dispatchCommand" =>
                                    {
                                        let command = req.payload["commandId"]
                                            .as_str()
                                            .unwrap_or_default()
                                            .to_owned();
                                        let text = req.payload["text"]
                                            .as_str()
                                            .unwrap_or_default()
                                            .to_owned();
                                        let att_ids: Vec<String> = req.payload["attachments"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .filter_map(|a| a["id"].as_str().map(str::to_owned))
                                            .collect();
                                        let mut ledger =
                                            ledger.lock().unwrap_or_else(|e| e.into_inner());
                                        ledger.dispatches.push((command.clone(), text.clone()));
                                        if ledger.drop_dispatches && !ledger.commit_before_drop {
                                            if let Some(tx) = ledger.dispatch_dropped.take() {
                                                let _ = tx.send(());
                                            }
                                            return;
                                        }
                                        // Matches `Engine::claim_attachments`: check the receipt
                                        // before claiming pending uploads; fail without a receipt
                                        // when a pending upload expired.
                                        let seen = ledger.receipts.contains(&command);
                                        if !seen && ledger.in_call {
                                            Some(FromServer::Exit {
                                                request_id: req.id,
                                                exit: Exit::fail(json!({
                                                    "_tag": "OrchestrationV2DispatchCommandError",
                                                    "message": "This thread is in a voice call. Try again after the call ends.",
                                                    "cause": {
                                                        "_tag": "OrchestrationThreadInVoiceCallError",
                                                        "threadId": req.payload["threadId"],
                                                        "retryable": true,
                                                    },
                                                })),
                                            })
                                        } else if !seen
                                            && att_ids
                                                .iter()
                                                .any(|id| ledger.expired_uploads.contains(id))
                                        {
                                            Some(FromServer::Exit {
                                                request_id: req.id,
                                                exit: Exit::fail(json!({
                                                    "message": "Attachment 'picked.png' cannot be sent: attachment not found (removed or expired)."
                                                })),
                                            })
                                        } else {
                                            if !seen {
                                                ledger.receipts.insert(command);
                                                ledger.posted.push(text);
                                                ledger.sent_attachments.push(att_ids);
                                            }
                                            if ledger.drop_dispatches && ledger.commit_before_drop {
                                                if let Some(tx) = ledger.dispatch_dropped.take() {
                                                    let _ = tx.send(());
                                                }
                                                return;
                                            }
                                            Some(FromServer::Exit {
                                                request_id: req.id,
                                                exit: Exit::success(json!({"sequence": 1})),
                                            })
                                        }
                                    }
                                    _ => None,
                                };
                                if let Some(answer) = answer
                                    && ws
                                        .send(Message::Text(encode_server_frame(&answer).into()))
                                        .await
                                        .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    });
                }
            });
            (
                url::Url::parse(&format!("http://{addr}")).unwrap_or_else(|e| panic!("{e}")),
                ledger,
                task,
            )
        }
    }

    /// Starts the delivery task with `saving` and `ready_uploads`, as a launch of the app does.
    fn start_with_ready(
        outbox: Outbox,
        files_dir: PathBuf,
        connection: Connection,
        status: watch::Receiver<FfiConnectionStatus>,
        saving: Saving,
        ready_uploads: ReadyUploads,
    ) -> (
        tokio::task::JoinHandle<()>,
        Arc<Notify>,
        mpsc::UnboundedReceiver<HashMap<String, Vec<FfiOutboxRow>>>,
        mpsc::UnboundedSender<(String, Vec<String>)>,
    ) {
        let nudge = Arc::new(Notify::new());
        let (rows_tx, rows_rx) = mpsc::unbounded_channel();
        let (echo_tx, echo_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            Durable {
                outbox,
                files_dir,
                nudge: nudge.clone(),
                saving,
                ready_uploads,
            },
            Live {
                uploads: conn_client::uploads::Uploads::new(connection.clone()),
                connection,
                status,
                disconnected: Arc::new(AtomicBool::new(false)),
                turn: Arc::new(|_: &str| conn_cache::TurnState::default()),
                rows: rows_tx,
                echoed: echo_rx,
            },
        ));
        (task, nudge, rows_rx, echo_tx)
    }

    /// Starts the delivery task on `path`, as a launch of the app does.
    fn start(
        outbox: Outbox,
        files_dir: PathBuf,
        connection: Connection,
        status: watch::Receiver<FfiConnectionStatus>,
    ) -> (
        tokio::task::JoinHandle<()>,
        Arc<Notify>,
        mpsc::UnboundedReceiver<HashMap<String, Vec<FfiOutboxRow>>>,
        mpsc::UnboundedSender<(String, Vec<String>)>,
    ) {
        start_with_ready(
            outbox,
            files_dir,
            connection,
            status,
            Saving::default(),
            ReadyUploads::default(),
        )
    }

    /// Waits until the delivery task lists rows that satisfy `done`.
    async fn rows_until(
        rows: &mut mpsc::UnboundedReceiver<HashMap<String, Vec<FfiOutboxRow>>>,
        nudge: &Notify,
        what: &str,
        done: impl Fn(&[FfiOutboxRow]) -> bool,
    ) -> Vec<FfiOutboxRow> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut last = Vec::new();
        while tokio::time::Instant::now() < deadline {
            nudge.notify_one();
            if let Ok(Some(map)) =
                tokio::time::timeout(Duration::from_millis(50), rows.recv()).await
            {
                let thread = map.get("t").cloned().unwrap_or_default();
                if done(&thread) {
                    return thread;
                }
                last = thread;
            }
        }
        panic!("timed out waiting until {what}: {last:#?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offline_replies_survive_a_restart_and_arrive_once_in_order() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let db = dir.path().join("local.sqlite3");
        let files_dir = dir.path().join("outbox-files");
        let scope = conn_cache::OutboxScope::new("pairing", "pairing");
        let (url, ledger) = fake::spawn().await;
        let (connection, mut events) = Connection::start(
            conn_client::ServerConfig {
                http_base_url: url,
                credential: conn_client::Credential::Bearer("test".into()),
            },
            &tokio::runtime::Handle::current(),
        );
        // The app's pump drains the connection's events; the driver stops without a reader.
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        let (status_tx, status) = watch::channel(FfiConnectionStatus::Reconnecting { attempt: 1 });

        // Offline: two replies saved, one edited, one more saved and withdrawn.
        let outbox = Outbox::open(&db, scope.clone())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let message = |text: &str| conn_cache::NewMessage {
            thread_id: "t".to_owned(),
            text: text.to_owned(),
            files: Vec::new(),
            intent: conn_cache::SendIntent::Auto,
            ids: None,
        };
        let (task, nudge, mut rows, _echo) = start(
            outbox.clone(),
            files_dir.clone(),
            connection.clone(),
            status.clone(),
        );
        let a = outbox
            .enqueue(message("first"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let b = outbox
            .enqueue(message("second"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let c = outbox
            .enqueue(message("third"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let waiting =
            rows_until(&mut rows, &nudge, "three rows wait", |rows| rows.len() == 3).await;
        assert!(
            waiting
                .iter()
                .all(|r| r.state == FfiOutboxState::Waiting && r.editable)
        );
        outbox
            .edit(&b.message_id, "second, edited", None)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        outbox
            .cancel(&c.message_id)
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        // The app is killed and launched again, still offline.
        task.abort();
        let _ = task.await;
        outbox.close().await;
        let outbox = Outbox::open(&db, scope)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let (_task, nudge, mut rows, echo) = start(outbox.clone(), files_dir, connection, status);
        let restored = rows_until(&mut rows, &nudge, "the replies come back", |rows| {
            rows.len() == 2
        })
        .await;
        assert_eq!(
            restored.iter().map(|r| r.text.as_str()).collect::<Vec<_>>(),
            ["first", "second, edited"]
        );
        assert!(
            ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dispatches
                .is_empty()
        );

        // Back online: both go, in order, once.
        let _ = status_tx.send(FfiConnectionStatus::Connected);
        let queued = rows_until(&mut rows, &nudge, "both are accepted", |rows| {
            rows.len() == 2 && rows.iter().all(|r| r.state == FfiOutboxState::Queued)
        })
        .await;
        assert!(queued.iter().all(|r| !r.editable));
        {
            let ledger = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(ledger.posted, ["first", "second, edited"]);
            assert_eq!(ledger.dispatches.len(), 2);
            assert_eq!(ledger.dispatches[0].0, a.command_id);
            assert_eq!(ledger.dispatches[1].0, b.command_id);
        }
        // The thread's rows arrive: the outbox rows go.
        let _ = echo.send(("t".to_owned(), vec![a.message_id, b.message_id]));
        rows_until(&mut rows, &nudge, "the rows go", <[FfiOutboxRow]>::is_empty).await;
        assert!(outbox.list().await.unwrap_or_default().is_empty());
        assert_eq!(
            ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dispatches
                .len(),
            2
        );
    }

    /// The server still closes the thread's last voice call, as after a hang-up or a lost
    /// connection: the message waits, with its ids, and lands once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_waits_while_a_voice_call_still_holds_its_thread() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let outbox = Outbox::open(
            &dir.path().join("local.sqlite3"),
            conn_cache::OutboxScope {
                account: "a".to_owned(),
                environment: "e".to_owned(),
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let (url, ledger) = fake::spawn().await;
        let held = |held| ledger.lock().unwrap_or_else(|e| e.into_inner()).in_call = held;
        held(true);
        outbox
            .enqueue(conn_cache::NewMessage {
                thread_id: "t".to_owned(),
                text: "after the call".to_owned(),
                files: Vec::new(),
                intent: conn_cache::SendIntent::Queue,
                ids: None,
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let (_status, status) = watch::channel(FfiConnectionStatus::Connected);
        let (_task, nudge, mut rows, _echo) =
            start(outbox, dir.path().join("files"), connect_fake(url), status);
        let waiting = rows_until(&mut rows, &nudge, "the refusal is known", |rows| {
            rows.first().is_some_and(|row| {
                row.state == FfiOutboxState::Failed || row.detail.is_some() && row.editable
            })
        })
        .await;
        assert_eq!(waiting[0].state, FfiOutboxState::Retrying, "{waiting:?}");
        held(false);
        rows_until(&mut rows, &nudge, "the server has it", |rows| {
            rows.first()
                .is_some_and(|row| row.state == FfiOutboxState::Queued)
        })
        .await;
        let ledger = ledger.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(ledger.posted, ["after the call"], "once");
        let ids: HashSet<_> = ledger.dispatches.iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), 1, "always the same command");
    }

    fn connect_fake(url: url::Url) -> Connection {
        let (connection, mut events) = Connection::start_with_options(
            conn_client::ServerConfig {
                http_base_url: url,
                credential: conn_client::Credential::Bearer("test".into()),
            },
            &tokio::runtime::Handle::current(),
            conn_client::StartOptions {
                protocol: conn_client::ProtocolPreference::JsonWsV2,
                ..conn_client::StartOptions::default()
            },
        );
        tokio::spawn(async move { while events.recv().await.is_some() {} });
        connection
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "test helper mirrors production enqueue_reply inputs"
    )]
    async fn stage_bound_reply(
        dir: &Path,
        files_dir: &Path,
        outbox: &Outbox,
        uploads: &conn_client::uploads::Uploads,
        saving: &Saving,
        ready_uploads: &ReadyUploads,
        message_id: &str,
        text: &str,
    ) -> String {
        let picked = dir.join(format!("{message_id}.png"));
        std::fs::write(&picked, text.as_bytes()).unwrap_or_else(|e| panic!("{e}"));
        let file = crate::composer::FfiComposerFile {
            id: format!("up-{message_id}"),
            path: picked.display().to_string(),
            name: "picked.png".to_owned(),
            mime_type: "image/png".to_owned(),
        };
        let _ = uploads
            .ready(vec![file.local()])
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let (attachment, uploaded_at) = uploads
            .ready_attachment(&file.id)
            .unwrap_or_else(|| panic!("eager upload must be ready"));
        // Hold `saving` across keep_files -> bind -> enqueue, matching production `core::enqueue_reply`.
        let _guard = saving.hold(message_id);
        let kept = keep_files(files_dir, message_id, &[file]).unwrap_or_else(|e| panic!("{e}"));
        let local_path = match &kept[0] {
            OutboxFile::Local { path, .. } => path.clone(),
            OutboxFile::Uploaded { .. } => panic!("keep_files must persist Local"),
        };
        ready_uploads.bind(local_path.clone(), attachment, uploaded_at);
        let _ = outbox
            .enqueue(conn_cache::NewMessage {
                thread_id: "t".to_owned(),
                text: text.to_owned(),
                files: kept,
                intent: conn_cache::SendIntent::Auto,
                ids: Some((format!("cmd-{message_id}"), message_id.to_owned())),
            })
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        drop(_guard);
        uploads.forget(&[format!("up-{message_id}")]);
        // Simulate the picker releasing its temp file right after enqueue returns.
        std::fs::remove_file(&picked).unwrap_or_else(|e| panic!("{e}"));
        local_path
    }

    fn test_wire(
        connection: &Connection,
        uploads: conn_client::uploads::Uploads,
        outbox: &Outbox,
        files_dir: &Path,
        ready_uploads: ReadyUploads,
    ) -> Wire {
        Wire {
            connection: connection.clone(),
            uploads,
            outbox: outbox.clone(),
            files_dir: files_dir.to_path_buf(),
            ready_uploads,
            uploaded_sources: UploadedSources::default(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ready_upload_reused_online_and_reuploaded_after_disconnect_expiry() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let outbox = Outbox::open(
            &dir.path().join("local.sqlite3"),
            conn_cache::OutboxScope::new("a", "e"),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let (url, ledger) = fake::spawn().await;
        let connection = connect_fake(url);
        let uploads = conn_client::uploads::Uploads::new(connection.clone());
        let saving = Saving::default();
        let ready_uploads = ReadyUploads::default();
        let (_status_tx, status) = watch::channel(FfiConnectionStatus::Connected);
        let (task, nudge, mut rows, _echo) = start_with_ready(
            outbox.clone(),
            files_dir.clone(),
            connection.clone(),
            status.clone(),
            saving.clone(),
            ready_uploads.clone(),
        );

        // 1. Online: delivers by reusing the fresh eager upload with no second upload.
        stage_bound_reply(
            dir.path(),
            &files_dir,
            &outbox,
            &uploads,
            &saving,
            &ready_uploads,
            "msg-online",
            "online",
        )
        .await;
        nudge.notify_one();
        rows_until(&mut rows, &nudge, "online reply queued", |r| {
            r.iter()
                .any(|row| row.message_id == "msg-online" && row.state == FfiOutboxState::Queued)
        })
        .await;
        {
            let l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(l.uploads, 1);
            assert_eq!(l.sent_attachments, vec![vec!["att-ready-1"]]);
        }

        // 2. Disconnect right after enqueue (picker releases temp file), then delay delivery past
        //    the 24h expiry; the next delivery must re-upload from the durable local copy.
        task.abort();
        let _ = task.await;
        let local_path = stage_bound_reply(
            dir.path(),
            &files_dir,
            &outbox,
            &uploads,
            &saving,
            &ready_uploads,
            "msg-delayed",
            "delayed",
        )
        .await;
        assert_eq!(std::fs::read(&local_path).unwrap_or_default(), b"delayed");
        ready_uploads.shift_back(Duration::from_secs(24 * 60 * 60));
        ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_uploads
            .insert("att-ready-2".to_owned());

        let (task, nudge, mut rows, _echo) = start_with_ready(
            outbox,
            files_dir,
            connection.clone(),
            status,
            saving,
            ready_uploads,
        );
        rows_until(&mut rows, &nudge, "delayed reply queued", |r| {
            r.iter()
                .any(|row| row.message_id == "msg-delayed" && row.state == FfiOutboxState::Queued)
        })
        .await;
        {
            let l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(l.uploads, 3, "expired upload must be re-uploaded from disk");
            assert_eq!(l.posted, ["online", "delayed"]);
            assert_eq!(l.sent_attachments[1], ["att-ready-3"]);
        }

        task.abort();
        connection.close();
    }

    /// Drops every dispatch on the fake server (optionally after committing) and closes `conn`
    /// on the first drop so `conn-client`'s retry-safe dispatch requeue terminates as `Retrying`.
    async fn deliver_until_dropped(
        outbox: &Outbox,
        message_id: &str,
        turn: &conn_cache::TurnState,
        wire: &Wire,
        conn: &Connection,
        ledger: &Arc<std::sync::Mutex<fake::Ledger>>,
        commit_before_drop: bool,
    ) -> OutboxEntry {
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
        {
            let mut l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            l.drop_dispatches = true;
            l.commit_before_drop = commit_before_drop;
            l.dispatch_dropped = Some(dropped_tx);
        }
        let close_conn = conn.clone();
        let closer = tokio::spawn(async move {
            if dropped_rx.await.is_ok() {
                close_conn.close();
            }
        });
        let settled = conn_cache::deliver(outbox, message_id, turn, wire, SEND_TIMEOUT)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("entry settled"));
        {
            let mut l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            l.drop_dispatches = false;
            l.commit_before_drop = false;
            l.dispatch_dropped = None;
        }
        let _ = closer.await;
        settled
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_delivery_after_set_uploaded_recovers_expired_upload_without_duplicates() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let outbox = Outbox::open(
            &dir.path().join("local.sqlite3"),
            conn_cache::OutboxScope::new("a", "e"),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let (url, ledger) = fake::spawn().await;
        let turn = conn_cache::TurnState::default();

        // A. Dispatch dropped before reaching the server; retry after restart + 24h expiry
        //    re-uploads from the durable local copy and lands once under the same commandId.
        let saving = Saving::default();
        let conn1 = connect_fake(url.clone());
        let uploads1 = conn_client::uploads::Uploads::new(conn1.clone());
        let ready1 = ReadyUploads::default();
        stage_bound_reply(
            dir.path(),
            &files_dir,
            &outbox,
            &uploads1,
            &saving,
            &ready1,
            "msg-retry",
            "retry",
        )
        .await;
        let wire1 = test_wire(&conn1, uploads1, &outbox, &files_dir, ready1);
        let first =
            deliver_until_dropped(&outbox, "msg-retry", &turn, &wire1, &conn1, &ledger, false)
                .await;
        assert_eq!(first.state, OutboxState::Retrying);
        assert!(
            matches!(&first.files[0], OutboxFile::Uploaded { .. }),
            "set_uploaded persisted Uploaded before dispatch"
        );

        ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_uploads
            .insert("att-ready-1".to_owned());
        // Fresh connection + empty in-memory maps simulate a restart before retry.
        let conn2 = connect_fake(url.clone());
        let uploads2 = conn_client::uploads::Uploads::new(conn2.clone());
        let wire2 = test_wire(
            &conn2,
            uploads2.clone(),
            &outbox,
            &files_dir,
            ReadyUploads::default(),
        );
        let second = conn_cache::deliver(&outbox, "msg-retry", &turn, &wire2, SEND_TIMEOUT)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("entry settled"));
        assert_eq!(second.state, OutboxState::Accepted);
        {
            let l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(l.uploads, 2);
            assert_eq!(l.posted, ["retry"]);
            assert_eq!(l.sent_attachments, vec![vec!["att-ready-2"]]);
        }

        // B. Dispatch dropped AFTER committing on the server; retry after expiry replays from
        //    the `commandId` receipt without re-uploading or duplicating.
        let ready2 = ReadyUploads::default();
        stage_bound_reply(
            dir.path(),
            &files_dir,
            &outbox,
            &uploads2,
            &saving,
            &ready2,
            "msg-dup",
            "dup",
        )
        .await;
        let wire2_dup = test_wire(&conn2, uploads2, &outbox, &files_dir, ready2);
        let interrupted =
            deliver_until_dropped(&outbox, "msg-dup", &turn, &wire2_dup, &conn2, &ledger, true)
                .await;
        assert_eq!(interrupted.state, OutboxState::Retrying);

        ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_uploads
            .insert("att-ready-3".to_owned());
        let conn3 = connect_fake(url);
        let wire3 = test_wire(
            &conn3,
            conn_client::uploads::Uploads::new(conn3.clone()),
            &outbox,
            &files_dir,
            ReadyUploads::default(),
        );
        let replayed = conn_cache::deliver(&outbox, "msg-dup", &turn, &wire3, SEND_TIMEOUT)
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("entry settled"));
        assert_eq!(replayed.state, OutboxState::Accepted);
        {
            let l = ledger.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(l.uploads, 3, "receipt replay must not re-upload");
            assert_eq!(
                l.posted,
                ["retry", "dup"],
                "receipt replay must not duplicate"
            );
        }
        conn3.close();
    }

    #[test]
    fn prune_preserves_entries_bound_after_candidate_snapshot() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let files_dir = dir.path().join("outbox-files");
        let ready = ReadyUploads::default();
        let sources = UploadedSources::default();
        let now = SystemTime::now();

        let orphan_path = files_dir.join("msg-orphan").join("0").display().to_string();
        let replaced_path = files_dir
            .join("msg-replaced")
            .join("0")
            .display()
            .to_string();
        let concurrent_path = files_dir.join("msg-new").join("0").display().to_string();

        let mk_att = |id: &str| {
            conn_contract::ChatAttachment::Image(conn_contract::ChatImageAttachment {
                r#type: conn_contract::lit::Image,
                id: id.to_owned(),
                name: "p.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: 4,
                source: None,
            })
        };

        ready.bind(orphan_path.clone(), mk_att("att-orphan"), now);
        ready.bind(replaced_path.clone(), mk_att("att-old"), now);
        sources.record(
            &mk_att("att-orphan"),
            LocalSource {
                path: orphan_path.clone(),
                name: "p.png".to_owned(),
                mime_type: "image/png".to_owned(),
            },
        );

        // Snapshot candidates before concurrent submit binds `msg-new` and replaces `msg-replaced`.
        let ready_candidates = ready.snapshot();
        let source_candidates = sources.snapshot();
        let held = HashSet::new();
        let entries: Vec<OutboxEntry> = Vec::new();

        // Concurrent submit binds `msg-new` and re-binds `msg-replaced` while `outbox.list()` is in flight.
        ready.bind(concurrent_path.clone(), mk_att("att-new"), now);
        ready.bind(replaced_path.clone(), mk_att("att-replaced"), now);
        sources.record(
            &mk_att("att-new"),
            LocalSource {
                path: concurrent_path.clone(),
                name: "p.png".to_owned(),
                mime_type: "image/png".to_owned(),
            },
        );

        ready.prune(&files_dir, &ready_candidates, &held, &entries, now);
        sources.prune(&files_dir, &source_candidates, &held, &entries);

        assert!(ready.get_fresh(&orphan_path, now).is_none());
        assert!(ready.get_fresh(&concurrent_path, now).is_some());
        assert!(ready.get_fresh(&replaced_path, now).is_some());
        assert!(sources.get("att-orphan").is_none());
        assert!(sources.get("att-new").is_some());
    }
}
