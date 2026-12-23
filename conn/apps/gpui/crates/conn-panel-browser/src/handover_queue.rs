//! The shared, ordered pending-input queue of an update handover.
//!
//! From the moment the outgoing Commander freezes its pages until it stops capturing, and from
//! its start until the new copy wins `outcome.json`, keyboard events and edit commands meant for
//! a handed-over page are not sent to it: they are appended to `pending-input.jsonl` in the
//! handover's channel folder, each stamped with `(page, ReplayId { handover_nonce, seq })` and a
//! `seq` shared by both processes. Whoever ends up controlling the page replays the queue with
//! those ids, and the host applies each id at most once (protocol v9), so a replay retried after
//! a crash never doubles a keystroke.
//!
//! Every read and write of the queue happens under [`INPUT_QUEUE_LOCK`] (a bounded wait). The
//! side that takes the queue over writes [`CLOSED`] under the lock first: appends after it are
//! refused. Lock order is fixed by the caller: `commit.lock` is always taken before
//! [`INPUT_QUEUE_LOCK`], never the other way round.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use conn_web_proto::{EditCommand, InputEvent, PageId, ReplayId};
use serde::{Deserialize, Serialize};

/// The queue file in the channel folder.
pub const QUEUE_FILE: &str = "pending-input.jsonl";
/// Taken for every read and write of [`QUEUE_FILE`].
pub const INPUT_QUEUE_LOCK: &str = "input-queue.lock";
/// Written once the queue was taken over: appends are refused from then on.
pub const CLOSED: &str = "input-queue.closed";
/// How long an append or a drain waits for [`INPUT_QUEUE_LOCK`].
pub const QUEUE_LOCK_WAIT: Duration = Duration::from_millis(250);
/// The poll of a bounded lock wait.
const LOCK_POLL: Duration = Duration::from_millis(2);

/// What a queued record replays.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueuedInput {
    /// A keyboard (or IME) input event.
    Event {
        /// The event.
        event: InputEvent,
    },
    /// A standard edit command.
    Edit {
        /// The command.
        command: EditCommand,
    },
}

/// One line of [`QUEUE_FILE`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedRecord {
    /// The page the input is for.
    pub page: u64,
    /// Its replay id: the handover's nonce and the queue's shared sequence.
    pub replay: ReplayId,
    /// The input.
    pub input: QueuedInput,
}

impl QueuedRecord {
    /// The page the input is for.
    #[must_use]
    pub fn page_id(&self) -> PageId {
        PageId(self.page)
    }
}

/// What [`append`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appended {
    /// Queued under this id.
    Queued(ReplayId),
    /// The queue is closed: the input was not queued.
    Closed,
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why)
}

/// The channel folder is a real folder that no one else can enter (its creator checks it is
/// this user's), so no other user can plant a link inside it.
fn verify_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refused("the handover folder is not a folder"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(refused("the handover folder is open to other users"));
    }
    Ok(())
}

fn open_private(path: &Path, append: bool) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = std::fs::OpenOptions::new();
    if std::fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_file()) {
        return Err(refused("a handover queue file is not a file"));
    }
    options.read(true).create(true).mode(0o600);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(false);
    }
    options.open(path)
}

/// Takes the lock file `name` in `dir`, waiting at most `wait`.
///
/// # Errors
///
/// [`io::ErrorKind::TimedOut`] when another process held it all along, or the open's error.
pub fn lock_within(dir: &Path, name: &str, wait: Duration) -> io::Result<File> {
    verify_dir(dir)?;
    let file = open_private(&dir.join(name), false)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{name} stayed held"),
            ));
        }
        std::thread::sleep(LOCK_POLL);
    }
}

/// The queue under [`INPUT_QUEUE_LOCK`]; dropping it lets go of the lock.
#[derive(Debug)]
pub struct LockedQueue {
    dir: PathBuf,
    _lock: File,
}

impl LockedQueue {
    /// Takes [`INPUT_QUEUE_LOCK`] in `dir`, waiting at most `wait`.
    ///
    /// # Errors
    ///
    /// As [`lock_within`].
    pub fn lock(dir: &Path, wait: Duration) -> io::Result<Self> {
        Ok(Self {
            dir: dir.to_owned(),
            _lock: lock_within(dir, INPUT_QUEUE_LOCK, wait)?,
        })
    }

    /// Whether the queue was closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        std::fs::symlink_metadata(self.dir.join(CLOSED)).is_ok_and(|meta| meta.is_file())
    }

    /// Closes the queue: later appends are refused.
    ///
    /// # Errors
    ///
    /// The write's error.
    pub fn close(&self) -> io::Result<()> {
        open_private(&self.dir.join(CLOSED), false).map(drop)
    }

    /// Every record in the queue, in order. A torn last line (a writer that died mid-write) is
    /// skipped.
    ///
    /// # Errors
    ///
    /// The read's error (a missing queue is empty).
    pub fn records(&self) -> io::Result<Vec<QueuedRecord>> {
        let path = self.dir.join(QUEUE_FILE);
        let file = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => open_private(&path, false)?,
            Ok(_) => return Err(refused("the input queue is not a file")),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let mut records = Vec::new();
        for line in io::BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<QueuedRecord>(&line) {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Appends `input` for `page` under the next shared sequence number, unless closed.
    ///
    /// # Errors
    ///
    /// The queue's read or write error.
    pub fn append(
        &self,
        handover_nonce: u64,
        page: PageId,
        input: QueuedInput,
    ) -> io::Result<Appended> {
        if self.is_closed() {
            return Ok(Appended::Closed);
        }
        let seq = self
            .records()?
            .iter()
            .map(|record| record.replay.seq)
            .max()
            .unwrap_or(0)
            + 1;
        let replay = ReplayId {
            handover_nonce,
            seq,
        };
        let record = QueuedRecord {
            page: page.0,
            replay,
            input,
        };
        let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut file = open_private(&self.dir.join(QUEUE_FILE), true)?;
        file.write_all(&line)?;
        file.sync_data()?;
        Ok(Appended::Queued(replay))
    }

    /// Empties the queue and reopens it: the records and the closed mark go, so a later
    /// handover of the same channel starts from nothing. Call it only after draining what the
    /// queue held, under the commit lock.
    ///
    /// # Errors
    ///
    /// A removal's error other than a missing file.
    pub fn reset(&self) -> io::Result<()> {
        for name in [QUEUE_FILE, CLOSED] {
            match std::fs::remove_file(self.dir.join(name)) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Closes the queue and returns every record (the take-over drain).
    ///
    /// # Errors
    ///
    /// As [`Self::close`] and [`Self::records`].
    pub fn close_and_drain(&self) -> io::Result<Vec<QueuedRecord>> {
        self.close()?;
        self.records()
    }
}

/// Appends `input` for `page` under [`INPUT_QUEUE_LOCK`] (bounded wait).
///
/// # Errors
///
/// As [`LockedQueue::lock`] and [`LockedQueue::append`].
pub fn append(
    dir: &Path,
    handover_nonce: u64,
    page: PageId,
    input: QueuedInput,
) -> io::Result<Appended> {
    LockedQueue::lock(dir, QUEUE_LOCK_WAIT)?.append(handover_nonce, page, input)
}

// ---- Capture ----------------------------------------------------------------------------

/// Where this process sends input for handed-over pages instead of to the page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Capture {
    /// The channel folder.
    pub dir: PathBuf,
    /// The handover's nonce.
    pub handover_nonce: u64,
    /// The pages whose input is queued.
    pub pages: HashSet<u64>,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

fn capture_slot() -> std::sync::MutexGuard<'static, Option<Capture>> {
    CAPTURE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts queueing input for `pages` (replacing an earlier capture).
pub fn start_capture(capture: Capture) {
    *capture_slot() = Some(capture);
}

/// Stops queueing input. An append under way finishes first (it holds the capture), so once
/// this returns the last captured event is in the queue. Returns the capture that ran.
pub fn stop_capture() -> Option<Capture> {
    capture_slot().take()
}

/// Whether input is being captured now.
#[must_use]
pub fn capturing() -> bool {
    capture_slot().is_some()
}

/// Queues `input` for `page` when a capture covers it: returns `true` when the input must not
/// be sent to the page (queued, or refused by a closed queue: its page is someone else's now).
pub fn capture(page: PageId, input: QueuedInput) -> bool {
    capture_inputs(page, [input])
}

// Keep a press and its Char together across stop_capture and the cutover drain.
fn capture_inputs(page: PageId, inputs: impl IntoIterator<Item = QueuedInput>) -> bool {
    let slot = capture_slot();
    let Some(capture) = slot.as_ref() else {
        return false;
    };
    if !capture.pages.contains(&page.0) {
        return false;
    }
    let result = LockedQueue::lock(&capture.dir, QUEUE_LOCK_WAIT).and_then(|queue| {
        for input in inputs {
            if queue.append(capture.handover_nonce, page, input)? == Appended::Closed {
                log::debug!("handover: the input queue closed; input dropped");
                break;
            }
        }
        Ok(())
    });
    if let Err(err) = result {
        log::warn!("handover: could not queue input: {err}");
    }
    true
}

/// The host protocol's edit command for `conn-web`'s.
#[must_use]
pub fn proto_edit_command(command: conn_web::EditCommand) -> EditCommand {
    match command {
        conn_web::EditCommand::Copy => EditCommand::Copy,
        conn_web::EditCommand::Cut => EditCommand::Cut,
        conn_web::EditCommand::Paste => EditCommand::Paste,
        conn_web::EditCommand::SelectAll => EditCommand::SelectAll,
        conn_web::EditCommand::Undo => EditCommand::Undo,
        conn_web::EditCommand::Redo => EditCommand::Redo,
    }
}

/// Queues a GPUI keystroke for `page` when a capture covers it (the incoming copy's observed
/// surfaces, which have no view to send it to). Returns whether it was taken.
pub fn capture_keystroke(page: PageId, keystroke: &gpui_kit::Keystroke, down: bool) -> bool {
    if !capturing() {
        return false;
    }
    if down && let Some(command) = crate::web_keyboard::standard_edit_command(keystroke) {
        return capture(
            page,
            QueuedInput::Edit {
                command: proto_edit_command(command),
            },
        );
    }
    if !down {
        let up = crate::web_keyboard::fallback_key_up_event(keystroke);
        return capture(
            page,
            QueuedInput::Event {
                event: conn_web::host_runtime::key_input(&up),
            },
        );
    }
    capture_key_down(page, keystroke, false)
}

pub(crate) fn capture_key_down(
    page: PageId,
    keystroke: &gpui_kit::Keystroke,
    is_held: bool,
) -> bool {
    capture_inputs(
        page,
        crate::web_keyboard::key_down_events(keystroke, is_held)
            .map(|event| QueuedInput::Event { event }),
    )
}

/// A lock on capture state for tests that start captures (they share one process-wide slot).
#[cfg(any(test, feature = "test-support"))]
pub static CAPTURE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use conn_web_proto::{KeyPhase, Modifiers};

    fn channel() -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::DirBuilderExt as _;
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path().join("conn-handover-1-ab");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("dir");
        (temp, dir)
    }

    fn key(code: u32) -> QueuedInput {
        QueuedInput::Event {
            event: InputEvent::Key {
                phase: KeyPhase::Down,
                key_code: code,
                text: None,
                modifiers: Modifiers::default(),
            },
        }
    }

    #[test]
    fn handover_queue_shares_one_ordered_sequence_and_refuses_after_close() {
        let (_temp, dir) = channel();
        let a = append(&dir, 9, PageId(1), key(65)).expect("append");
        let b = append(
            &dir,
            9,
            PageId(2),
            QueuedInput::Edit {
                command: EditCommand::Paste,
            },
        )
        .expect("append");
        assert_eq!(
            a,
            Appended::Queued(ReplayId {
                handover_nonce: 9,
                seq: 1
            })
        );
        assert_eq!(
            b,
            Appended::Queued(ReplayId {
                handover_nonce: 9,
                seq: 2
            })
        );
        let queue = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        let drained = queue.close_and_drain().expect("drain");
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].page_id(), PageId(1));
        assert_eq!(drained[1].replay.seq, 2);
        drop(queue);
        assert_eq!(
            append(&dir, 9, PageId(1), key(66)).expect("append"),
            Appended::Closed,
            "appends after CLOSED are refused"
        );
        let queue = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        assert_eq!(queue.records().expect("records").len(), 2);
    }

    #[test]
    fn handover_queue_lock_wait_is_bounded() {
        let (_temp, dir) = channel();
        let held = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        let started = Instant::now();
        let err = append(&dir, 1, PageId(1), key(65)).expect_err("held");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < QUEUE_LOCK_WAIT * 4);
        drop(held);
        assert!(append(&dir, 1, PageId(1), key(65)).is_ok());
    }

    #[test]
    fn handover_queue_skips_a_torn_last_line() {
        let (_temp, dir) = channel();
        append(&dir, 3, PageId(1), key(65)).expect("append");
        let mut file = open_private(&dir.join(QUEUE_FILE), true).expect("open");
        file.write_all(b"{\"page\":1,\"repl").expect("torn");
        drop(file);
        let queue = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        assert_eq!(queue.records().expect("records").len(), 1);
    }

    #[test]
    fn handover_capture_queues_only_its_pages_until_stopped() {
        let _serial = CAPTURE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (_temp, dir) = channel();
        start_capture(Capture {
            dir: dir.clone(),
            handover_nonce: 5,
            pages: HashSet::from([7]),
        });
        assert!(
            capture(PageId(7), key(65)),
            "a captured page's input is taken"
        );
        assert!(!capture(PageId(8), key(65)), "another page's input goes on");
        let ran = stop_capture().expect("capture ran");
        assert_eq!(ran.handover_nonce, 5);
        assert!(
            !capture(PageId(7), key(66)),
            "after stopping nothing is taken"
        );
        let queue = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        let records = queue.records().expect("records");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].page, 7);
    }
}
