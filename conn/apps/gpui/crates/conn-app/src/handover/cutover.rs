//! Who controls the handed-over pages: the outgoing app's `offer.json`, the one immutable
//! `outcome.json`, the commit, the cutover and the rollback.
//!
//! Both processes race to publish `outcome.json` with `hard_link(tmp, outcome.json)`: the kernel
//! lets exactly one link succeed (`EEXIST` for the other), even when a peer is stopped while it
//! holds [`COMMIT_LOCK`]. The winner decides: `cutover_complete` (the new copy keeps the pages)
//! or `cancel` (the outgoing app takes them back and retires the new copy).
//!
//! Lock order is strict: [`COMMIT_LOCK`] before [`INPUT_QUEUE_LOCK`]. A drain that takes the
//! queue over goes through [`CommitLock::lock_queue`], so the order holds by construction. Every
//! lock wait is bounded.
//!
//! [`INPUT_QUEUE_LOCK`]: conn_panel_browser::handover_queue::INPUT_QUEUE_LOCK

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use conn_panel_browser::handover_queue::{self, LockedQueue, QUEUE_LOCK_WAIT, QueuedRecord};
use conn_state::WindowPanelId;
use serde::{Deserialize, Serialize};

use super::{
    BoundProfile, DONE, GO, Go, GroupWindows, Pid, Started, read_file, read_message, write_message,
};

/// The outgoing app's offer, written before `open -n -g` and refreshed right before sealing.
pub(crate) const OFFER: &str = "offer.json";
/// The one immutable decision: [`Outcome`].
pub(crate) const OUTCOME: &str = "outcome.json";
/// The outgoing app heard DONE, and all it captured so far is in the queue.
pub(crate) const OUTGOING_QUIESCED: &str = "outgoing-quiesced.json";
/// Taken for the commit and the cutover.
pub(crate) const COMMIT_LOCK: &str = "commit.lock";

/// The outgoing app's one absolute wait for `outcome.json` after DONE.
pub(crate) const CUTOVER_TIMEOUT: Duration = Duration::from_secs(1);
/// The outgoing app's one bounded look at DONE under [`COMMIT_LOCK`].
pub(crate) const DONE_CHECK_WAIT: Duration = Duration::from_millis(500);
/// How long the new copy waits for [`COMMIT_LOCK`].
pub(crate) const COMMIT_LOCK_WAIT: Duration = Duration::from_millis(500);
/// How long the new copy waits for [`OUTGOING_QUIESCED`] (or the old process to exit, or an
/// outcome): past the outgoing app's own deadline, so it never outlives it.
pub(crate) const QUIESCED_WAIT: Duration = Duration::from_secs(3);
/// How long the outgoing app's pages may take to seal their input.
pub(crate) const SEAL_TIMEOUT: Duration = Duration::from_millis(500);
/// How long the outgoing app waits for a cancelled new copy to exit before it rolls back
/// regardless (keeping the channel for it).
pub(crate) const RETIRE_LIMIT: Duration = Duration::from_secs(5);

/// The CEF host process: pid and start time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HostIncarnation {
    pub(crate) pid: u32,
    pub(crate) start_time_us: u64,
}

impl HostIncarnation {
    pub(crate) fn from_web(incarnation: conn_web::ipc::ProcessIncarnation) -> Self {
        Self {
            pid: incarnation.pid,
            start_time_us: incarnation.start_time_us,
        }
    }

    pub(crate) fn to_web(self) -> conn_web::ipc::ProcessIncarnation {
        conn_web::ipc::ProcessIncarnation {
            pid: self.pid,
            start_time_us: self.start_time_us,
        }
    }
}

/// Whose page it is in the app.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PageOwner {
    /// A Browser tab.
    BrowserTab { tab: u64 },
    /// A web panel, by its ledger key.
    Panel { owner_panel_key: String },
    /// A page of a panel window, by the id its panel has for good and the key it has in the profile
    /// it belongs to, bound or not.
    WindowPanel {
        panel: WindowPanelId,
        owner_key: String,
    },
}

/// Where the new copy shows a page.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum PagePlace {
    RightPanel,
    Window(WindowPanelId),
}

impl PageOwner {
    pub(crate) fn place(&self) -> PagePlace {
        match self {
            Self::BrowserTab { .. } | Self::Panel { .. } => PagePlace::RightPanel,
            Self::WindowPanel { panel, .. } => PagePlace::Window(panel.clone()),
        }
    }
}

/// One handed-over page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HandoverPageBinding {
    pub(crate) owner: PageOwner,
    pub(crate) page: u64,
    /// The page has keyboard focus.
    #[serde(default)]
    pub(crate) focused: bool,
    /// The page shows in the right panel or in its window (observed before READY).
    #[serde(default)]
    pub(crate) visible: bool,
    /// It holds text that was typed into it. The copy that takes the page over cannot see that.
    #[serde(default = "may_be_typed")]
    pub(crate) typed: bool,
}

/// A copy that does not say whether a page holds text leaves it open. Then it does: an agent that is
/// refused to close the page loses nothing, and text that is closed is lost.
fn may_be_typed() -> bool {
    true
}

/// `offer.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Offer {
    /// The outgoing app, OS-verified.
    pub(crate) outgoing: Started,
    pub(crate) cef_host_incarnation: Option<HostIncarnation>,
    pub(crate) handover_nonce: u64,
    pub(crate) pages: Vec<HandoverPageBinding>,
    /// The panel windows as they were when this was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) group_windows: Option<GroupWindows>,
    /// The bound profile then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) profile: Option<BoundProfile>,
}

/// The pages that show, each with where: one in the right panel and one in each window.
pub(crate) fn visible_pages(pages: &[HandoverPageBinding]) -> Vec<(PagePlace, u64)> {
    let mut visible: Vec<(PagePlace, u64)> = Vec::new();
    for binding in pages.iter().filter(|binding| binding.visible) {
        let place = binding.owner.place();
        if visible.iter().all(|(taken, _)| *taken != place) {
            visible.push((place, binding.page));
        }
    }
    visible
}

impl Offer {
    /// How many panel windows are open (`handover.log`).
    pub(crate) fn window_count(&self) -> usize {
        self.group_windows
            .as_ref()
            .map_or(0, |now| now.windows.len())
    }

    /// The pages, in order.
    pub(crate) fn page_ids(&self) -> Vec<u64> {
        self.pages.iter().map(|binding| binding.page).collect()
    }
}

/// What `outcome.json` decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutcomeKind {
    CutoverComplete,
    Cancel,
}

/// `outcome.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Outcome {
    pub(crate) kind: OutcomeKind,
    /// Who published it.
    pub(crate) pid: u32,
}

/// What [`publish_outcome`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Published {
    /// This process's outcome is the one.
    Won,
    /// Another was published first (`None`: it could not be read).
    Lost(Option<Outcome>),
}

/// The published outcome, if any.
pub(crate) fn read_outcome(dir: &Path) -> Option<Outcome> {
    read_message(dir, OUTCOME)
}

/// Whether an outcome was published (readable or not).
pub(crate) fn outcome_exists(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(OUTCOME)).is_ok()
}

/// Publishes `kind` as the one outcome: a whole private temporary file, then
/// `hard_link(tmp, outcome.json)`, which fails with `EEXIST` for every publisher but the first.
///
/// # Errors
///
/// The channel's or the temporary file's error (then nothing was published).
pub(crate) fn publish_outcome(dir: &Path, kind: OutcomeKind) -> io::Result<Published> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    super::verify_channel(dir)?;
    let pid = std::process::id();
    let tmp = dir.join(format!(
        ".outcome.{pid}.{}.tmp",
        super::new_nonce().unwrap_or_default()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let json = serde_json::to_vec(&Outcome { kind, pid }).map_err(io::Error::other)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    drop(file);
    let linked = written.and_then(|()| std::fs::hard_link(&tmp, dir.join(OUTCOME)));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(Published::Won),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Ok(Published::Lost(read_outcome(dir)))
        }
        Err(err) => Err(err),
    }
}

/// [`COMMIT_LOCK`], held until dropped.
pub(crate) struct CommitLock {
    dir: std::path::PathBuf,
    _file: std::fs::File,
}

impl CommitLock {
    /// Takes [`COMMIT_LOCK`], waiting at most `wait`.
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::TimedOut`] when another process held it all along.
    pub(crate) fn take(dir: &Path, wait: Duration) -> io::Result<Self> {
        super::verify_channel(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            _file: conn_panel_browser::handover_queue::lock_within(dir, COMMIT_LOCK, wait)?,
        })
    }

    /// Takes the input queue's lock while this one is held: the only way a take-over drain
    /// locks the queue, so [`COMMIT_LOCK`] always comes first.
    ///
    /// # Errors
    ///
    /// As [`LockedQueue::lock`].
    pub(crate) fn lock_queue(&self) -> io::Result<LockedQueue> {
        LockedQueue::lock(&self.dir, QUEUE_LOCK_WAIT)
    }
}

/// The pages the new copy observes and takes over.
pub(crate) trait GuestPages {
    /// Lifts read-only mode once and takes control of `pages`. Returns those the host answered
    /// for: this copy controls it now, or it is closed.
    #[must_use]
    fn promote(&mut self, pages: &[u64]) -> Vec<u64>;
    /// Lets go of the pages promoted so far without closing one: the outgoing app takes them
    /// back.
    fn give_back(&mut self);
    /// Replays queued input on the promoted pages.
    fn replay(&mut self, records: &[QueuedRecord]);
}

impl GuestPages for conn_panel_browser::handover_observer::ObserverSession {
    fn promote(&mut self, pages: &[u64]) -> Vec<u64> {
        let ids: Vec<_> = pages
            .iter()
            .map(|page| conn_panel_browser::handover_observer::PageId(*page))
            .collect();
        let report = Self::promote(self, &ids);
        super::note(format_args!(
            "promote promoted={} unknown={} failed={}",
            report.promoted.len(),
            report.unknown.len(),
            report.failed.len()
        ));
        let settled = report.promoted.iter().chain(&report.unknown);
        settled.map(|page| page.0).collect()
    }

    fn give_back(&mut self) {
        Self::give_back(self);
        super::note("gave_back pages=all");
    }

    fn replay(&mut self, records: &[QueuedRecord]) {
        let sent = Self::replay(self, records);
        super::note(format_args!("replay sent={sent}"));
    }
}

/// The new copy's observer session, shared with its paint loop until the exclusive start
/// takes it.
pub(crate) type SharedSession = std::sync::Arc<
    std::sync::Mutex<Option<conn_panel_browser::handover_observer::ObserverSession>>,
>;

/// The new copy's pages through its shared session. Without one the host answers for none.
pub(crate) struct SessionPages(pub(crate) Option<SharedSession>);

impl GuestPages for SessionPages {
    fn promote(&mut self, pages: &[u64]) -> Vec<u64> {
        let mut session = self.0.as_ref().and_then(|session| session.lock().ok());
        let session = session.as_mut().and_then(|session| session.as_mut());
        session.map_or_else(Vec::new, |session| GuestPages::promote(session, pages))
    }

    fn give_back(&mut self) {
        if let Some(session) = &self.0
            && let Ok(mut session) = session.lock()
            && let Some(session) = session.as_mut()
        {
            GuestPages::give_back(session);
        }
    }

    fn replay(&mut self, records: &[QueuedRecord]) {
        if let Some(session) = &self.0
            && let Ok(mut session) = session.lock()
            && let Some(session) = session.as_mut()
        {
            GuestPages::replay(session, records);
        }
    }
}

/// How the new copy's commit ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitStep {
    /// DONE is written; the cutover runs next.
    Done,
    /// The outgoing app took GO back, an outcome exists, the lock stayed held, or a page could not
    /// be promoted (then every page went back and the cancel is published): quit.
    Refused,
}

/// The new copy commits: under [`COMMIT_LOCK`] it checks GO and that no outcome exists,
/// promotes GO's pages, replays what the queue holds so far, writes DONE and lets go of the
/// lock at once. All pages change over or none. This is the one place that decides it: the host has
/// answered for every page of GO, that this copy controls it or that it is closed. Anything else, in
/// whatever state the connection is, replays no input, gives the others back and publishes `cancel`,
/// so the outgoing app takes over again at once.
pub(crate) fn guest_commit(dir: &Path, pages: &mut dyn GuestPages) -> CommitStep {
    let Ok(lock) = CommitLock::take(dir, COMMIT_LOCK_WAIT) else {
        return CommitStep::Refused;
    };
    if outcome_exists(dir) {
        return CommitStep::Refused;
    }
    let Some(go) = read_message::<Go>(dir, GO) else {
        return CommitStep::Refused;
    };
    let call_off = |pages: &mut dyn GuestPages, why: &str| {
        super::note(format_args!("commit refused reason={why}"));
        pages.give_back();
        if let Err(err) = publish_outcome(dir, OutcomeKind::Cancel) {
            log::warn!("handover: could not publish the refusal: {err}");
        }
        CommitStep::Refused
    };
    let settled = pages.promote(&go.page_ids());
    if !go.page_ids().iter().all(|page| settled.contains(page)) {
        return call_off(pages, "page_not_promoted");
    }
    replay_queue(lock.lock_queue(), pages);
    let done = Pid {
        pid: std::process::id(),
    };
    if write_message(dir, DONE, &done).is_err() {
        return call_off(pages, "done_not_written");
    }
    drop(lock);
    CommitStep::Done
}

/// How a take-over ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CutoverResult {
    /// This copy published `cutover_complete`: it keeps the pages.
    Won,
    /// The outgoing app's `cancel` (or another outcome) came first: quit, detaching.
    Lost,
}

/// Replays what is queued so far. The session sends each record once.
fn replay_queue(queue: io::Result<LockedQueue>, pages: &mut dyn GuestPages) {
    match queue.and_then(|queue| queue.records()) {
        Ok(records) => pages.replay(&records),
        Err(err) => log::warn!("handover: could not read the input queue: {err}"),
    }
}

/// This copy won and the old process still runs: what either window took since reaches the pages
/// now. The last of it follows once that process is gone.
pub(crate) fn follow_queue(dir: &Path, pages: &mut dyn GuestPages) {
    replay_queue(LockedQueue::lock(dir, QUEUE_LOCK_WAIT), pages);
}

/// After DONE: waits (bounded) for the outgoing app to have heard it (or exit), then under
/// [`COMMIT_LOCK`] replays what came since and races for `cutover_complete`. Keys go on being
/// queued, by both copies ([`follow_queue`]). Losing gives every page back.
pub(crate) fn guest_cutover(
    dir: &Path,
    pages: &mut dyn GuestPages,
    outgoing_gone: &dyn Fn() -> bool,
    poll: Duration,
) -> CutoverResult {
    let result = race_for_cutover(dir, pages, outgoing_gone, poll);
    if result == CutoverResult::Lost {
        pages.give_back();
    }
    result
}

fn race_for_cutover(
    dir: &Path,
    pages: &mut dyn GuestPages,
    outgoing_gone: &dyn Fn() -> bool,
    poll: Duration,
) -> CutoverResult {
    let started = Instant::now();
    loop {
        if outcome_exists(dir) {
            return CutoverResult::Lost;
        }
        if read_file(dir, OUTGOING_QUIESCED).is_some() || outgoing_gone() {
            break;
        }
        if started.elapsed() >= QUIESCED_WAIT {
            // The outgoing app's own deadline has passed: it cancels (or died).
            return CutoverResult::Lost;
        }
        std::thread::sleep(poll);
    }
    let Ok(lock) = CommitLock::take(dir, COMMIT_LOCK_WAIT) else {
        return CutoverResult::Lost;
    };
    if outcome_exists(dir) {
        return CutoverResult::Lost;
    }
    replay_queue(lock.lock_queue(), pages);
    let published = publish_outcome(dir, OutcomeKind::CutoverComplete);
    drop(lock);
    match published {
        Ok(Published::Won) => CutoverResult::Won,
        Ok(Published::Lost(_)) | Err(_) => CutoverResult::Lost,
    }
}

/// The old process died without an outcome (before or after GO): under [`COMMIT_LOCK`] this
/// copy wins `cutover_complete` first, then re-reads the pages (GO's, else the refreshed
/// offer's), promotes them, and takes the queue over.
pub(crate) fn guest_takeover(dir: &Path, pages: &mut dyn GuestPages) -> CutoverResult {
    let Ok(lock) = CommitLock::take(dir, COMMIT_LOCK_WAIT) else {
        return CutoverResult::Lost;
    };
    match publish_outcome(dir, OutcomeKind::CutoverComplete) {
        Ok(Published::Won) => {}
        Ok(Published::Lost(_)) | Err(_) => return CutoverResult::Lost,
    }
    let ids = read_message::<Go>(dir, GO)
        .filter(|go| !go.pages.is_empty())
        .map(|go| go.page_ids())
        .or_else(|| read_message::<Offer>(dir, OFFER).map(|offer| offer.page_ids()))
        .unwrap_or_default();
    // Nobody is left to take a page back: one that fails loads again.
    let _ = pages.promote(&ids);
    replay_queue(lock.lock_queue(), pages);
    drop(lock);
    CutoverResult::Won
}

/// How the outgoing app's handover ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutgoingEnd {
    /// The new copy won `cutover_complete` and runs: quit, detaching.
    QuitDetach,
    /// This app keeps its pages: reclaim them and replay the queue. `retire_guest`: the new
    /// copy may still run and is retired first (signalled only while its identity verifies).
    Rollback { retire_guest: bool },
}

/// Resolves a cancel: publishes `cancel` unless an outcome exists. A guest that won
/// `cutover_complete` is never signalled; if it already died this app reclaims instead.
pub(crate) fn resolve_cancel(
    dir: &Path,
    started: Option<Started>,
    alive: &dyn Fn(Started) -> bool,
) -> OutgoingEnd {
    let guest_alive = started.is_some_and(alive);
    match publish_outcome(dir, OutcomeKind::Cancel) {
        Ok(Published::Won) => OutgoingEnd::Rollback { retire_guest: true },
        Ok(Published::Lost(Some(Outcome {
            kind: OutcomeKind::CutoverComplete,
            ..
        }))) if guest_alive => OutgoingEnd::QuitDetach,
        Ok(Published::Lost(Some(Outcome {
            kind: OutcomeKind::CutoverComplete,
            ..
        }))) => OutgoingEnd::Rollback {
            retire_guest: false,
        },
        // Our own earlier cancel, or one that cannot be read: this app keeps its pages.
        Ok(Published::Lost(_)) => OutgoingEnd::Rollback { retire_guest: true },
        Err(err) => {
            log::warn!("handover: could not publish the cancel: {err}");
            OutgoingEnd::Rollback { retire_guest: true }
        }
    }
}

/// The outgoing app after GO: waits for DONE (at most `done_timeout`), looks at it once under a
/// bounded [`COMMIT_LOCK`], and when the verified new copy said DONE stops capturing
/// (`quiesce`), writes [`OUTGOING_QUIESCED`] and waits once, up to one absolute
/// [`CUTOVER_TIMEOUT`] deadline, for the outcome. Anything else cancels.
pub(crate) fn outgoing_after_go(
    dir: &Path,
    started: Started,
    alive: &dyn Fn(Started) -> bool,
    quiesce: &mut dyn FnMut(),
    done_timeout: Duration,
    poll: Duration,
) -> OutgoingEnd {
    let sent = Instant::now();
    while sent.elapsed() < done_timeout
        && !super::committed(dir, started)
        && !outcome_exists(dir)
        && alive(started)
    {
        std::thread::sleep(poll);
    }
    let done = match CommitLock::take(dir, DONE_CHECK_WAIT) {
        Ok(lock) => {
            let done = super::committed(dir, started);
            drop(lock);
            done
        }
        Err(err) => {
            super::note(format_args!("commit_lock timed_out error={err}"));
            false
        }
    };
    if done && alive(started) {
        quiesce();
        if let Err(err) = write_message(
            dir,
            OUTGOING_QUIESCED,
            &Pid {
                pid: std::process::id(),
            },
        ) {
            log::warn!("handover: could not say quiesced: {err}");
        }
        // One absolute deadline, never restarted.
        let deadline = Instant::now() + CUTOVER_TIMEOUT;
        while Instant::now() < deadline && !outcome_exists(dir) {
            std::thread::sleep(poll);
        }
    }
    resolve_cancel(dir, Some(started), alive)
}

/// Waits for a cancelled new copy to exit: a grace, then `SIGTERM`, then `SIGKILL`, each only
/// while `started` still names that process (re-verified right before the signal, never a
/// reused pid) and only when `may_signal`. Gives up after [`RETIRE_LIMIT`]. Returns whether it
/// is gone.
pub(crate) fn retire_guest(
    dir: &Path,
    started: Option<Started>,
    may_signal: bool,
    poll: Duration,
) -> bool {
    let gone = || {
        super::lock_free(dir, super::INCOMING_LOCK) && !started.is_some_and(super::process_matches)
    };
    let since = Instant::now();
    let mut signals = 0_u32;
    while !gone() {
        if since.elapsed() >= RETIRE_LIMIT {
            super::note("guest_retire gave_up=true");
            return false;
        }
        if may_signal && signals < 2 && since.elapsed() >= super::CANCEL_GRACE * (signals + 1) {
            if let Some(started) = started {
                super::terminate(started, signals == 1);
            }
            signals += 1;
        }
        std::thread::sleep(poll);
    }
    super::note(format_args!(
        "guest_gone ms={} signals={signals}",
        since.elapsed().as_millis()
    ));
    true
}

/// The outgoing app's pages. Their handles are known before the first key is captured, so every way
/// out can give the keys back.
pub(crate) trait OutgoingPages {
    /// Takes control of each sealed page again and reopens its input. Whether all are back: a page
    /// that closed is no loss.
    fn take_back(&self) -> bool;
    /// Sends queued input with its replay ids, in order. Whether all of it went out.
    fn deliver(&self, records: &[QueuedRecord]) -> bool;
    /// Lets the host forget the handover's replay ids.
    fn finalize(&self, handover_nonce: u64);
}

/// The one way back: this app keeps its pages. Takes them back, however long the host needs to
/// answer: a page left frozen would stay so for good. Keys go on being queued until then. Then
/// delivers everything typed since the capture began, into whichever copy; from there on input goes
/// straight to the pages again. The new copy is gone by now, or waits, warm, for a later GO. Returns
/// whether everything was delivered, so the channel may go.
pub(crate) fn give_back(
    dir: &Path,
    pages: &dyn OutgoingPages,
    handover_nonce: u64,
    poll: Duration,
) -> bool {
    while !pages.take_back() {
        std::thread::sleep(poll);
    }
    // Before the queue's lock, as everywhere. A new copy that hangs while it holds this one reads
    // nothing any more.
    let _lock = CommitLock::take(dir, COMMIT_LOCK_WAIT);
    match handover_queue::deliver_and_end(dir, |records| pages.deliver(records)) {
        Ok(count) => {
            pages.finalize(handover_nonce);
            super::note(format_args!("give_back delivered={count}"));
            true
        }
        Err(err) => {
            log::warn!("handover: the queued input is lost: {err}");
            super::note("give_back gave_up=true");
            handover_queue::give_up();
            false
        }
    }
}

/// The outgoing app's live pages: each binding's page and a handle on its commands.
#[derive(Default)]
pub(crate) struct ClientPages(pub(crate) Vec<(u64, conn_web::proxy::PageClient)>);

impl ClientPages {
    /// The pages that are not in `others`.
    pub(crate) fn without(self, others: &Self) -> Self {
        let known = |page: u64| others.0.iter().any(|(other, _)| *other == page);
        Self(
            self.0
                .into_iter()
                .filter(|(page, _)| !known(*page))
                .collect(),
        )
    }

    /// Freezes and seals every page's input. Returns how many sealed.
    pub(crate) fn freeze_and_seal(&self) -> usize {
        self.0
            .iter()
            .filter(
                |(page, client)| match client.freeze_and_seal_input(SEAL_TIMEOUT) {
                    Ok(_) => true,
                    Err(err) => {
                        log::warn!("handover: page {page} did not seal: {err}");
                        false
                    }
                },
            )
            .count()
    }
}

impl OutgoingPages for ClientPages {
    fn take_back(&self) -> bool {
        let mut back = true;
        for (page, client) in &self.0 {
            if !client.is_frozen() || !client.is_open() {
                continue;
            }
            if let Err(err) = client.reclaim_controller_and_unfreeze() {
                log::warn!("handover: page {page} is not back: {err}");
                back &= !client.is_open();
            }
        }
        back
    }

    fn deliver(&self, records: &[QueuedRecord]) -> bool {
        use conn_panel_browser::handover_queue::QueuedInput;
        for record in records {
            let client = self.0.iter().find(|(page, _)| *page == record.page);
            let Some((_, client)) = client.filter(|(_, client)| client.is_open()) else {
                // Its page closed.
                continue;
            };
            let sent = match &record.input {
                QueuedInput::Event { event } => client.replay_input(event.clone(), record.replay),
                QueuedInput::Edit { command } => {
                    client.replay_edit_command(*command, record.replay)
                }
            };
            if let Err(err) = sent
                && client.is_open()
            {
                log::warn!("handover: a queued input was not sent: {err}");
                return false;
            }
        }
        // Behind the keys, which were typed before the page lost the focus.
        for (_, client) in &self.0 {
            let _ = client.send_kept_focus();
        }
        true
    }

    fn finalize(&self, handover_nonce: u64) {
        for (page, client) in &self.0 {
            if let Err(err) = client.finalize_handover_replay(handover_nonce) {
                log::debug!("handover: page {page} kept its replay ids: {err}");
            }
        }
    }
}

/// A random handover nonce.
pub(crate) fn new_handover_nonce() -> u64 {
    use std::io::Read as _;
    let mut bytes = [0_u8; 8];
    let read =
        std::fs::File::open("/dev/urandom").and_then(|mut random| random.read_exact(&mut bytes));
    if read.is_err() {
        // Unique enough without the random source: the time and this process.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        return now ^ u64::from(std::process::id()).rotate_left(32);
    }
    u64::from_ne_bytes(bytes).max(1)
}

/// This process's OS-verified identity.
pub(crate) fn own_identity() -> Started {
    let pid = std::process::id();
    Started {
        pid,
        start_time: super::process_start_time(pid).unwrap_or(0),
    }
}

/// Whether `started` names a running process the OS verifies (a known, matching start time).
pub(crate) fn verified_alive(started: Started) -> bool {
    super::process_matches(started)
}

#[cfg(test)]
#[cfg(target_os = "macos")]
#[path = "cutover_tests.rs"]
mod tests;
