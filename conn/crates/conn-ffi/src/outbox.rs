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
use std::time::Duration;

use conn_cache::{Outbox, OutboxEntry, OutboxFile, OutboxState};
use conn_client::Connection;
use tokio::sync::{Notify, mpsc, watch};

use crate::types::{FfiAttachment, FfiConnectionStatus, FfiThreadSnapshot, FfiTimelineEntry};

/// How long one dispatch waits for the server before it counts as unanswered.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// The longest the delivery task sleeps without a nudge.
const IDLE_WAKE: Duration = Duration::from_secs(30);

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

/// Prepares the picked files for durable outbox storage: reuses any attachment that the eager
/// picker uploader already finished on the server as `OutboxFile::Uploaded`, and copies only the
/// remaining local files into the outbox's private folder so they outlive the picker's temporary
/// copies and app restarts.
///
/// # Errors
/// Returns the filesystem error; the caller then keeps the draft.
pub(crate) fn keep_files(
    files_dir: &Path,
    message_id: &str,
    files: &[crate::composer::FfiComposerFile],
    uploads: Option<&conn_client::uploads::Uploads>,
) -> std::io::Result<Vec<OutboxFile>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let dir = files_dir.join(message_id);
    let mut created_dir = false;
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            if let Some(attachment) = uploads.and_then(|u| u.take_ready(&file.id)) {
                return Ok(OutboxFile::Uploaded {
                    attachment: conn_contract::to_json(&attachment),
                });
            }
            if !created_dir {
                std::fs::create_dir_all(&dir)?;
                created_dir = true;
            }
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
    let mut live: HashSet<&str> = entries.iter().map(|e| e.message_id.as_str()).collect();
    for entry in entries {
        for file in &entry.files {
            if let OutboxFile::Local { path, .. } = file
                && let Ok(rest) = Path::new(path).strip_prefix(files_dir)
                && let Some(std::path::Component::Normal(folder)) = rest.components().next()
                && let Some(folder) = folder.to_str()
            {
                live.insert(folder);
            }
        }
    }
    for folder in folders {
        if !live.contains(folder.as_str()) && !saving.contains(folder) {
            let _ = std::fs::remove_dir_all(files_dir.join(folder));
        }
    }
}

/// Lists the outbox and sweeps the files no entry needs. `None` when the list would not read:
/// then nothing is deleted.
async fn list_and_sweep(
    outbox: &Outbox,
    files_dir: &Path,
    saving: &Saving,
) -> Option<Vec<OutboxEntry>> {
    let folders = file_folders(files_dir);
    let held = saving.snapshot();
    match outbox.list().await {
        Ok(entries) => {
            sweep_files(files_dir, &folders, &held, &entries);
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
fn idle_wait(next_retry_at: Option<i64>, now: i64, connected: bool) -> Duration {
    match next_retry_at {
        Some(at) if connected && at > now => {
            Duration::from_millis(u64::try_from(at - now).unwrap_or(0)).min(IDLE_WAKE)
        }
        _ => IDLE_WAKE,
    }
}

/// The connection's side of a delivery.
struct Wire {
    connection: Connection,
    uploads: conn_client::uploads::Uploads,
}

impl conn_cache::Transport for Wire {
    fn dispatch(
        &self,
        command: conn_contract::OrchestrationV2Command,
    ) -> impl std::future::Future<Output = Result<serde_json::Value, conn_client::ClientError>> + Send
    {
        let connection = self.connection.clone();
        async move { connection.dispatch_command(command).await }
    }

    fn upload(
        &self,
        file: &OutboxFile,
    ) -> impl std::future::Future<
        Output = Result<conn_contract::ChatAttachment, conn_cache::UploadFailure>,
    > + Send {
        let uploads = self.uploads.clone();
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
            if std::fs::metadata(&path).is_err() {
                return Err(conn_cache::UploadFailure::Unavailable(
                    "the file is no longer on this device".to_owned(),
                ));
            }
            let id = format!("outbox:{path}");
            let local = conn_client::uploads::LocalFile {
                source: conn_client::uploads::FileSource::Path(PathBuf::from(&path)),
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
                    Err(if std::fs::metadata(&path).is_err() {
                        conn_cache::UploadFailure::Unavailable(reason)
                    } else {
                        conn_cache::UploadFailure::Transient(reason)
                    })
                }
            }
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
}

/// What the delivery task shows: every entry's row, by thread.
pub(crate) type RowsTx = mpsc::UnboundedSender<HashMap<String, Vec<FfiOutboxRow>>>;

/// The live state the delivery task reads for each send.
pub(crate) struct Live {
    pub(crate) connection: Connection,
    pub(crate) uploads: conn_client::uploads::Uploads,
    pub(crate) status: watch::Receiver<FfiConnectionStatus>,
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
    } = durable;
    if let Err(err) = outbox.recover().await {
        eprintln!("conn-ffi: outbox recovery failed: {err}");
    }
    let wire = Arc::new(Wire {
        connection: live.connection.clone(),
        uploads: live.uploads.clone(),
    });
    let mut delivering: HashSet<String> = HashSet::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<String>();
    loop {
        let connected = matches!(*live.status.borrow(), FfiConnectionStatus::Connected);
        let now = now_ms();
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
                Err(err) => eprintln!("conn-ffi: outbox read failed: {err}"),
            }
        }
        // A failed read keeps the rows shown last time and deletes no files.
        if let Some(entries) = list_and_sweep(&outbox, &files_dir, &saving).await
            && live
                .rows
                .send(rows_by_thread(&entries, connected, &delivering))
                .is_err()
        {
            return;
        }
        let wait = idle_wait(outbox.next_retry_at().await.ok().flatten(), now, connected);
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
            () = tokio::time::sleep(wait) => {}
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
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
            None,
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
                list_and_sweep(&outbox, &files_dir, &Saving::default())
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
            IDLE_WAKE,
            "offline after a restart"
        );
        assert_eq!(
            idle_wait(Some(now + 5_000), now, false),
            IDLE_WAKE,
            "offline, later"
        );
        assert_eq!(
            idle_wait(Some(now - 1), now, true),
            IDLE_WAKE,
            "due and already started"
        );
        assert_eq!(
            idle_wait(Some(now + 2_000), now, true),
            Duration::from_secs(2)
        );
        assert_eq!(idle_wait(Some(now + 120_000), now, true), IDLE_WAKE);
        assert_eq!(idle_wait(None, now, true), IDLE_WAKE);
    }

    /// A fake Conn Server that keeps a receipt per `commandId`, and records what landed.
    mod fake {
        use std::sync::{Arc, Mutex};

        use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
        use futures::{SinkExt as _, StreamExt as _};
        use serde_json::json;
        use tokio_tungstenite::tungstenite::Message;

        #[derive(Default)]
        pub(super) struct Ledger {
            pub receipts: std::collections::HashSet<String>,
            pub dispatches: Vec<(String, String)>,
            pub posted: Vec<String>,
        }

        pub(super) async fn spawn() -> (url::Url, Arc<Mutex<Ledger>>) {
            let ledger = Arc::new(Mutex::new(Ledger::default()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let addr = listener.local_addr().unwrap_or_else(|e| panic!("{e}"));
            let server = ledger.clone();
            tokio::spawn(async move {
                while let Ok((tcp, _)) = listener.accept().await {
                    let ledger = server.clone();
                    tokio::spawn(async move {
                        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                            return;
                        };
                        while let Some(Ok(Message::Text(text))) = ws.next().await {
                            for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                                let answer = match frame {
                                    FromClient::Ping => Some(FromServer::Pong),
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
                                        let mut ledger =
                                            ledger.lock().unwrap_or_else(|e| e.into_inner());
                                        ledger.dispatches.push((command.clone(), text.clone()));
                                        if ledger.receipts.insert(command) {
                                            ledger.posted.push(text);
                                        }
                                        Some(FromServer::Exit {
                                            request_id: req.id,
                                            exit: Exit::success(json!({"sequence": 1})),
                                        })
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
            )
        }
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
        let nudge = Arc::new(Notify::new());
        let (rows_tx, rows_rx) = mpsc::unbounded_channel();
        let (echo_tx, echo_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(
            Durable {
                outbox,
                files_dir,
                nudge: nudge.clone(),
                saving: Saving::default(),
            },
            Live {
                uploads: conn_client::uploads::Uploads::new(connection.clone()),
                connection,
                status,
                turn: Arc::new(|_: &str| conn_cache::TurnState::default()),
                rows: rows_tx,
                echoed: echo_rx,
            },
        ));
        (task, nudge, rows_rx, echo_tx)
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
}
