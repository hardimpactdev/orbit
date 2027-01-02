//! The keyboard input for the app's pages while they change over, and its one way through.
//!
//! From the first captured key until it is delivered, every keyboard event and edit command meant
//! for a page of the handover goes into the queue, whichever copy the user types into: it is
//! appended to `pending-input.jsonl` in the handover's channel folder, stamped with `(page, ReplayId
//! { handover_nonce, seq })` and a `seq` shared by both processes. The queue ends in exactly one of
//! two ways: the outgoing app has its pages back and delivers it ([`deliver_and_end`]), or the new
//! copy promoted every page and the old process is gone ([`deliver_and_hold`]). Both take the last
//! records and end the capture in one step, which no key can fall into: only then does input go
//! straight to a page, after what was queued. Until a page's surface is there the new copy holds
//! its input in memory ([`take_held`]).
//!
//! The replay ids let whoever delivers retry, and both copies deliver meanwhile: the host applies
//! each id at most once (protocol v9), so nothing is typed twice.
//!
//! Typed text belongs to its page, not to the copy that saw it typed. This module keeps which pages
//! hold some that their own surface does not know of ([`holds_text`]): text from before the update,
//! which GO tells ([`note_text`]), and what the queue delivered, in either copy.
//!
//! Every read and write of the queue happens under [`INPUT_QUEUE_LOCK`] (a bounded wait). Input
//! that could not be written then waits in memory, ahead of what follows. Lock order is fixed by
//! the caller: `commit.lock` is always taken before [`INPUT_QUEUE_LOCK`], never the other way round.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use conn_web_proto::{EditCommand, InputEvent, KeyPhase, PageId, ReplayId};
use serde::{Deserialize, Serialize};

/// The queue file in the channel folder.
pub const QUEUE_FILE: &str = "pending-input.jsonl";
/// Taken for every read and write of [`QUEUE_FILE`].
pub const INPUT_QUEUE_LOCK: &str = "input-queue.lock";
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

impl QueuedInput {
    /// Whether it may change text in the page. In doubt it does.
    fn edits_text(&self) -> bool {
        // Backspace and Delete, and Control with a letter, which edits a line on a Mac.
        const ERASES: [u32; 2] = [0x08, 0x2E];
        match self {
            Self::Edit { command } => {
                !matches!(command, EditCommand::Copy | EditCommand::SelectAll)
            }
            Self::Event { event } => match event {
                InputEvent::ImeCommit { .. } => true,
                InputEvent::Key {
                    phase,
                    key_code,
                    modifiers,
                    ..
                } => match phase {
                    KeyPhase::Char => true,
                    KeyPhase::Down => ERASES.contains(key_code) || modifiers.control,
                    KeyPhase::Up => false,
                },
                _ => false,
            },
        }
    }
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

    /// Appends `input` for `page` under the next shared sequence number.
    ///
    /// # Errors
    ///
    /// The queue's read or write error.
    pub fn append(
        &self,
        handover_nonce: u64,
        page: PageId,
        input: &QueuedInput,
    ) -> io::Result<ReplayId> {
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
            input: input.clone(),
        };
        let mut line = serde_json::to_vec(&record).map_err(io::Error::other)?;
        line.push(b'\n');
        let mut file = open_private(&self.dir.join(QUEUE_FILE), true)?;
        file.write_all(&line)?;
        file.sync_data()?;
        Ok(replay)
    }

    /// Empties the queue, once everything in it was delivered: a later handover of the same
    /// channel starts from nothing.
    ///
    /// # Errors
    ///
    /// The removal's error other than a missing file.
    pub fn reset(&self) -> io::Result<()> {
        match std::fs::remove_file(self.dir.join(QUEUE_FILE)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        }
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
    input: &QueuedInput,
) -> io::Result<ReplayId> {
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

/// Where the input for the handover's pages goes now.
enum Keeper {
    /// Into the shared queue: two copies run. What could not be written waits in order.
    Shared {
        capture: Capture,
        unwritten: Vec<(PageId, QueuedInput)>,
    },
    /// Into memory, by page: this copy has the pages, and their surfaces are not there yet.
    Held(HashMap<u64, Vec<QueuedInput>>),
}

#[cfg(not(any(test, feature = "test-support")))]
static KEEPER: Mutex<Option<Keeper>> = Mutex::new(None);
/// The pages that hold text their surface does not know of ([`holds_text`]).
#[cfg(not(any(test, feature = "test-support")))]
static TEXT: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Each test is an app of its own, and so is each thread of a test with two copies.
    static KEEPER: std::cell::Cell<&'static Mutex<Option<Keeper>>> =
        std::cell::Cell::new(Box::leak(Box::default()));
    static TEXT: std::cell::Cell<&'static Mutex<BTreeSet<u64>>> =
        std::cell::Cell::new(Box::leak(Box::default()));
}

/// Makes the thread that calls the result work on this thread's input.
#[cfg(any(test, feature = "test-support"))]
pub fn share_for_test() -> impl FnOnce() + Send {
    let (keeper, text) = (KEEPER.get(), TEXT.get());
    move || {
        KEEPER.set(keeper);
        TEXT.set(text);
    }
}

/// A process starts on this thread: it knows of no page that holds text.
#[cfg(any(test, feature = "test-support"))]
pub fn forget_texts_for_test() {
    texts().clear();
}

// ---- Text in the pages ------------------------------------------------------------------

/// Taken last, and never held while [`KEEPER`] is waited for.
fn texts() -> std::sync::MutexGuard<'static, BTreeSet<u64>> {
    #[cfg(any(test, feature = "test-support"))]
    let texts = TEXT.get();
    #[cfg(not(any(test, feature = "test-support")))]
    let texts = &TEXT;
    texts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `pages` hold text that was typed into them, whoever saw it.
pub fn note_text(pages: impl IntoIterator<Item = u64>) {
    texts().extend(pages);
}

/// Whether `page` holds text that came with it or through the queue. Its surface knows of what was
/// typed into the surface itself.
#[must_use]
pub fn holds_text(page: PageId) -> bool {
    texts().contains(&page.0)
}

/// Whether `page` holds such text, or gets some yet: while its input goes into the queue, the other
/// copy can have put text there.
#[must_use]
pub fn may_hold_text(page: PageId) -> bool {
    // The queue first: what it delivers is noted before it lets the page go.
    let waits = match keeper().as_ref() {
        Some(Keeper::Shared { capture, .. }) => capture.pages.contains(&page.0),
        Some(Keeper::Held(held)) => held
            .get(&page.0)
            .is_some_and(|held| held.iter().any(QueuedInput::edits_text)),
        None => false,
    };
    waits || holds_text(page)
}

/// A new document started in `page`: what was typed into the one before is gone.
pub fn forget_text(page: PageId) {
    texts().remove(&page.0);
}

fn keeper() -> std::sync::MutexGuard<'static, Option<Keeper>> {
    #[cfg(any(test, feature = "test-support"))]
    let keeper = KEEPER.get();
    #[cfg(not(any(test, feature = "test-support")))]
    let keeper = &KEEPER;
    keeper
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Queues the input for the capture's pages from now on. An earlier capture of the same channel
/// goes on with these pages.
pub fn start_capture(capture: Capture) {
    let mut keeper = keeper();
    let unwritten = match keeper.take() {
        Some(Keeper::Shared {
            capture: before,
            unwritten,
        }) if before.dir == capture.dir => unwritten,
        _ => Vec::new(),
    };
    *keeper = Some(Keeper::Shared { capture, unwritten });
}

/// Whether input for a page of a handover is kept now.
#[must_use]
pub fn capturing() -> bool {
    keeper().is_some()
}

/// Queues `input` for `page` when it is one of the handover's: returns `true` when the input must
/// not be sent to the page.
pub fn capture(page: PageId, input: QueuedInput) -> bool {
    capture_inputs(page, [input])
}

// A press and its Char stay together: nothing ends the capture between the two.
fn capture_inputs(page: PageId, inputs: impl IntoIterator<Item = QueuedInput>) -> bool {
    match keeper().as_mut() {
        None => false,
        Some(Keeper::Held(held)) => {
            let Some(held) = held.get_mut(&page.0) else {
                return false;
            };
            held.extend(inputs);
            true
        }
        Some(Keeper::Shared { capture, unwritten }) => {
            if !capture.pages.contains(&page.0) {
                return false;
            }
            unwritten.extend(inputs.into_iter().map(|input| (page, input)));
            let written = LockedQueue::lock(&capture.dir, QUEUE_LOCK_WAIT)
                .and_then(|queue| write(&queue, capture.handover_nonce, unwritten));
            if let Err(err) = written {
                log::warn!("handover: input waits for the queue: {err}");
            }
            true
        }
    }
}

/// Moves `unwritten` into the queue, in order.
fn write(
    queue: &LockedQueue,
    nonce: u64,
    unwritten: &mut Vec<(PageId, QueuedInput)>,
) -> io::Result<()> {
    while let Some((page, input)) = unwritten.first() {
        queue.append(nonce, *page, input)?;
        unwritten.remove(0);
    }
    Ok(())
}

/// Tries again to write what this copy could not queue so far. Whether everything is there.
pub fn write_waiting() -> bool {
    let mut keeper = keeper();
    let Some(Keeper::Shared { capture, unwritten }) = keeper.as_mut() else {
        return true;
    };
    unwritten.is_empty()
        || LockedQueue::lock(&capture.dir, QUEUE_LOCK_WAIT)
            .and_then(|queue| write(&queue, capture.handover_nonce, unwritten))
            .is_ok()
}

/// The outgoing app has its pages back: `deliver` gets everything queued in `dir`, in order, and
/// says whether it reached the pages. Then the queue is empty and the capture over, in one step:
/// the next key goes straight to its page, behind these. When it did not, nothing changes: keys
/// go on being queued. Returns how many records were delivered.
///
/// # Errors
///
/// The queue could not be read, or was not delivered.
pub fn deliver_and_end(
    dir: &Path,
    deliver: impl FnOnce(&[QueuedRecord]) -> bool,
) -> io::Result<usize> {
    deliver_then(dir, deliver, None)
}

/// The new copy has `pages` and the old process is gone: as [`deliver_and_end`], but the next keys
/// are held here until the surface of their page takes them ([`take_held`]).
///
/// # Errors
///
/// As [`deliver_and_end`].
pub fn deliver_and_hold(
    dir: &Path,
    pages: impl IntoIterator<Item = u64>,
    deliver: impl FnOnce(&[QueuedRecord]) -> bool,
) -> io::Result<usize> {
    let held = pages.into_iter().map(|page| (page, Vec::new())).collect();
    deliver_then(dir, deliver, Some(Keeper::Held(held)))
}

fn deliver_then(
    dir: &Path,
    deliver: impl FnOnce(&[QueuedRecord]) -> bool,
    next: Option<Keeper>,
) -> io::Result<usize> {
    // Held throughout: a key that comes now waits, and is captured or sent by what comes next.
    let mut keeper = keeper();
    let queue = LockedQueue::lock(dir, QUEUE_LOCK_WAIT)?;
    if let Some(Keeper::Shared { capture, unwritten }) = keeper.as_mut() {
        write(&queue, capture.handover_nonce, unwritten)?;
    }
    let records = queue.records()?;
    if !deliver(&records) {
        return Err(io::Error::other("the queued input did not reach its page"));
    }
    let edits = records.iter().filter(|record| record.input.edits_text());
    note_text(edits.map(|record| record.page));
    queue.reset()?;
    *keeper = next;
    Ok(records.len())
}

/// The surface of `page` is there: what was held for it, in order. Its input goes straight to the
/// page from now on.
#[must_use]
pub fn take_held(page: PageId) -> Vec<QueuedInput> {
    match keeper().as_mut() {
        Some(Keeper::Held(held)) => {
            let inputs = held.get(&page.0).map_or(&[][..], Vec::as_slice);
            if inputs.iter().any(QueuedInput::edits_text) {
                note_text([page.0]);
            }
            held.remove(&page.0).unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// The queue cannot be delivered, as its host or its channel is gone: input goes to the pages
/// again, whatever they are now. What was queued stays in the channel. Some of it can have reached
/// its page before, and nobody knows of which: each of those pages counts as holding text. An agent
/// that is refused to close one loses nothing, and text that is closed is lost.
pub fn give_up() {
    let mut keeper = keeper();
    if let Some(Keeper::Shared { capture, .. }) = keeper.as_ref() {
        note_text(capture.pages.iter().copied());
    }
    *keeper = None;
}

/// Forgets the input no surface took: the pages it was for are gone.
pub fn release_held() {
    let mut keeper = keeper();
    if matches!(*keeper, Some(Keeper::Held(_))) {
        *keeper = None;
    }
}

/// Sends what was held for `page` through its new view.
pub(crate) fn deliver_held(view: &conn_web::host_runtime::HostView) {
    send(&view.client(), take_held(view.page_id()));
}

/// Sends a GPUI keystroke straight to the page of `client`: its surface is there, and has not taken
/// the keyboard from its stand-in yet.
pub fn send_keystroke(
    client: &conn_web::proxy::PageClient,
    keystroke: &gpui_kit::Keystroke,
    down: bool,
) {
    let inputs = keystroke_inputs(keystroke, down);
    if inputs.iter().any(QueuedInput::edits_text) {
        note_text([client.id().0]);
    }
    send(client, inputs);
}

fn send(client: &conn_web::proxy::PageClient, inputs: Vec<QueuedInput>) {
    for input in inputs {
        let sent = match input {
            QueuedInput::Event { event } => client.input(event),
            QueuedInput::Edit { command } => client.execute_edit_command(command),
        };
        if let Err(err) = sent {
            log::warn!("handover: an input was not sent: {err}");
        }
    }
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
    capture_inputs(page, keystroke_inputs(keystroke, down))
}

/// What a page gets of a GPUI keystroke.
fn keystroke_inputs(keystroke: &gpui_kit::Keystroke, down: bool) -> Vec<QueuedInput> {
    if !down {
        let up = crate::web_keyboard::fallback_key_up_event(keystroke);
        return vec![QueuedInput::Event {
            event: conn_web::host_runtime::key_input(&up),
        }];
    }
    if let Some(command) = crate::web_keyboard::standard_edit_command(keystroke) {
        return vec![QueuedInput::Edit {
            command: proto_edit_command(command),
        }];
    }
    crate::web_keyboard::key_down_events(keystroke, false)
        .map(|event| QueuedInput::Event { event })
        .collect()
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

    fn seqs(records: &[QueuedRecord]) -> Vec<(u64, u64)> {
        let seqs = records
            .iter()
            .map(|record| (record.page, record.replay.seq));
        seqs.collect()
    }

    fn start(dir: &Path, pages: &[u64]) {
        start_capture(Capture {
            dir: dir.to_owned(),
            handover_nonce: 9,
            pages: pages.iter().copied().collect(),
        });
    }

    #[test]
    fn handover_queue_shares_one_ordered_sequence_and_empties_only_once_delivered() {
        let (_temp, dir) = channel();
        let paste = QueuedInput::Edit {
            command: EditCommand::Paste,
        };
        let first = append(&dir, 9, PageId(1), &key(65)).expect("append");
        let second = append(&dir, 9, PageId(2), &paste).expect("append");
        assert_eq!((first.seq, second.seq), (1, 2));
        let undelivered = deliver_and_end(&dir, |records| {
            assert_eq!(seqs(records), [(1, 1), (2, 2)]);
            false
        });
        assert!(undelivered.is_err());
        let count = deliver_and_end(&dir, |records| {
            assert_eq!(seqs(records), [(1, 1), (2, 2)], "nothing was lost");
            true
        });
        assert_eq!(count.expect("delivered"), 2);
        assert_eq!(deliver_and_end(&dir, |_| true).expect("empty"), 0);
    }

    #[test]
    fn handover_queue_lock_wait_is_bounded_and_the_input_waits_in_order() {
        let (_temp, dir) = channel();
        start(&dir, &[1]);
        let held = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        let started = Instant::now();
        assert!(capture(PageId(1), key(65)), "never sent past the queue");
        assert!(started.elapsed() < QUEUE_LOCK_WAIT * 4);
        assert!(!write_waiting());
        drop(held);
        assert!(capture(PageId(1), key(66)));
        assert!(write_waiting());
        let count = deliver_and_end(&dir, |records| {
            let inputs: Vec<_> = records.iter().map(|record| record.input.clone()).collect();
            assert_eq!(inputs, [key(65), key(66)]);
            true
        });
        assert_eq!(count.expect("delivered"), 2);
    }

    #[test]
    fn handover_queue_skips_a_torn_last_line() {
        let (_temp, dir) = channel();
        append(&dir, 3, PageId(1), &key(65)).expect("append");
        let mut file = open_private(&dir.join(QUEUE_FILE), true).expect("open");
        file.write_all(b"{\"page\":1,\"repl").expect("torn");
        drop(file);
        let queue = LockedQueue::lock(&dir, QUEUE_LOCK_WAIT).expect("lock");
        assert_eq!(queue.records().expect("records").len(), 1);
    }

    #[test]
    fn handover_capture_queues_only_its_pages_until_they_are_delivered() {
        let (_temp, dir) = channel();
        start(&dir, &[7]);
        assert!(capture(PageId(7), key(65)));
        assert!(!capture(PageId(8), key(65)), "another page's input goes on");
        // A page that opened since joins, and nothing queued so far is lost.
        start(&dir, &[7, 8]);
        assert!(capture(PageId(8), key(66)));
        assert!(deliver_and_end(&dir, |_| false).is_err());
        assert!(
            capture(PageId(7), key(67)),
            "still queued: it was not delivered"
        );
        let count = deliver_and_end(&dir, |records| {
            assert_eq!(seqs(records), [(7, 1), (8, 2), (7, 3)]);
            true
        });
        assert_eq!(count.expect("delivered"), 3);
        assert!(!capture(PageId(7), key(68)), "now it goes to its page");
        assert!(!capturing());
    }

    #[test]
    fn input_after_the_old_copy_is_gone_is_held_until_its_surface_takes_it() {
        let (_temp, dir) = channel();
        start(&dir, &[7, 8]);
        assert!(capture(PageId(7), key(65)));
        let count = deliver_and_hold(&dir, [7, 8], |records| records.len() == 1);
        assert_eq!(count.expect("delivered"), 1);
        assert!(capturing());
        assert!(capture(PageId(7), key(66)) && capture(PageId(8), key(67)));
        assert!(capture(PageId(7), key(68)));
        assert!(!capture(PageId(9), key(69)), "a page of its own");
        assert_eq!(take_held(PageId(7)), [key(66), key(68)], "in order, once");
        assert!(take_held(PageId(7)).is_empty());
        assert!(!capture(PageId(7), key(70)), "now it goes to the page");
        release_held();
        assert!(!capturing() && !capture(PageId(8), key(71)));
    }
}
