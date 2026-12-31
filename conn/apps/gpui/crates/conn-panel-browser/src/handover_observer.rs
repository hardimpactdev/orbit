//! The new copy's live view of the outgoing Conn's pages during an update handover.
//!
//! Before it says READY, the new copy connects read-only to the CEF host the outgoing app
//! drives ([`HostRuntime::try_connect_existing_read_only`]), checks it is the host the outgoing
//! app named in `offer.json`, and observes the visible pages
//! ([`HostRuntime::observe_view_for_incarnation`]). An observed surface paints the page's own
//! frames in place of the surface it does not mount yet; on any mismatch or failure the place
//! stays empty until the new copy's own browser draws the page.
//!
//! READY waits for a frame that was actually read and is non-empty ([`rendered`]): a page's
//! frame ring starts at generation 1 before any frame exists, so a generation alone never counts.
//!
//! On commit the session lifts read-only mode once, promotes each handed-over page to
//! controller, replays the shared input queue with its replay ids, and keeps the promoted views
//! in a registry ([`take_promoted_view`]) so the surfaces that later mount reuse them instead of
//! attaching a second time. Finalizing the replay ids waits for the old process to exit.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use conn_web::FrameSnapshot;
use conn_web::host_client::ExistingHost;
use conn_web::host_runtime::{HostRuntime, HostView, ReattachError};
use conn_web::ipc::ProcessIncarnation;
pub use conn_web_proto::{PageId, ReplayId};

use crate::handover_queue::{QueuedInput, QueuedRecord};

/// How long READY waits for an observed page's first rendered frame before it goes without one.
pub const OBSERVER_FRAME_WAIT: Duration = Duration::from_secs(2);
/// How long the host may take to resolve replayed input.
const CONFIRM_WAIT: Duration = Duration::from_millis(500);
/// The poll of that wait.
pub const OBSERVER_FRAME_POLL: Duration = Duration::from_millis(15);

/// Why observing a page failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObserveError {
    /// The host no longer holds the page.
    UnknownPage,
    /// The running host is another process than the one offered.
    IncarnationChanged,
    /// Anything else.
    Failed(String),
}

impl From<ReattachError> for ObserveError {
    fn from(err: ReattachError) -> Self {
        match err {
            ReattachError::UnknownPage => Self::UnknownPage,
            ReattachError::IncarnationChanged => Self::IncarnationChanged,
            other => Self::Failed(other.to_string()),
        }
    }
}

/// A page the outgoing app hands over.
#[derive(Debug, Clone)]
pub struct HandoverPage {
    /// The page.
    pub page: PageId,
    /// A handle on its commands. Only a test's stand-in page has none.
    pub client: Option<conn_web::proxy::PageClient>,
}

impl HandoverPage {
    /// The page of `view`.
    pub(crate) fn of(view: &HostView) -> Self {
        Self {
            page: view.page_id(),
            client: Some(view.client()),
        }
    }
}

/// One observed page.
pub trait ObservedPage: Send {
    /// The newest frame read from the page's ring, if any.
    fn latest_frame(&self) -> Option<FrameSnapshot>;
    /// Takes control of the page.
    ///
    /// # Errors
    ///
    /// [`ObserveError::UnknownPage`] when the page closed meanwhile, else the host's refusal.
    fn promote(&self) -> Result<(), ObserveError>;
    /// Replays one queued input under `replay`.
    ///
    /// # Errors
    ///
    /// The host's refusal.
    fn replay(&self, input: &QueuedInput, replay: ReplayId) -> Result<(), String>;
    /// Whether the host still has the page.
    fn is_open(&self) -> bool;
    /// Whether the host applied or refused everything replayed so far.
    fn confirm(&self) -> bool;
    /// Lets the host forget the handover's replay ids.
    ///
    /// # Errors
    ///
    /// The host's refusal.
    fn finalize(&self, handover_nonce: u64) -> Result<(), String>;
    /// The real view, for a surface to adopt (test pages have none).
    fn into_host_view(self: Box<Self>) -> Option<HostView>;
}

/// The host the new copy observes.
pub trait ObserverHost: Send + Sync {
    /// Connects read-only to the running host.
    ///
    /// # Errors
    ///
    /// Why there is no connection. [`ObserverFallback::may_answer_later`] says whether the host
    /// only could not be asked now.
    fn connect_read_only(&self) -> Result<ProcessIncarnation, ObserverFallback>;
    /// Observes `page`, only in the host `expected`.
    ///
    /// # Errors
    ///
    /// As [`ObserveError`].
    fn observe(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<Box<dyn ObservedPage>, ObserveError>;
    /// Lifts read-only mode for the commit.
    ///
    /// # Errors
    ///
    /// The host's refusal.
    fn end_read_only_for_commit(&self) -> Result<(), String>;
}

/// The real host: [`HostRuntime::global`].
#[derive(Debug, Clone, Copy, Default)]
pub struct RuntimeHost;

impl ObserverHost for RuntimeHost {
    fn connect_read_only(&self) -> Result<ProcessIncarnation, ObserverFallback> {
        let failed = |why: &dyn std::fmt::Display| ObserverFallback::Failed(why.to_string());
        let runtime = HostRuntime::global();
        if !runtime.is_running() {
            let exe = std::env::current_exe().map_err(|err| failed(&err))?;
            let connector = conn_web::host_runtime::conn_mac_read_only_connector(exe);
            match runtime.try_connect_existing_read_only(connector) {
                Ok(ExistingHost::Attached(_generation)) => {}
                Ok(ExistingHost::Absent) => return Err(ObserverFallback::NoHost),
                Ok(ExistingHost::OtherBuild) => return Err(ObserverFallback::OtherBuild),
                Ok(ExistingHost::Busy(why)) => return Err(failed(&why)),
                Err(err) => return Err(failed(&err)),
            }
        }
        runtime
            .incarnation()
            .ok_or_else(|| failed(&"the host's process could not be read"))
    }

    fn observe(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<Box<dyn ObservedPage>, ObserveError> {
        let view = HostRuntime::global().observe_view_for_incarnation(expected, page)?;
        view.resume_events();
        Ok(Box::new(view))
    }

    fn end_read_only_for_commit(&self) -> Result<(), String> {
        let runtime = HostRuntime::global();
        if !runtime.is_read_only() {
            return Ok(());
        }
        runtime
            .end_read_only_for_commit()
            .map_err(|err| err.to_string())
    }
}

impl ObservedPage for HostView {
    fn latest_frame(&self) -> Option<FrameSnapshot> {
        HostView::latest_frame(self)
    }

    fn promote(&self) -> Result<(), ObserveError> {
        self.promote_to_controller().map(drop)?;
        Ok(())
    }

    fn replay(&self, input: &QueuedInput, replay: ReplayId) -> Result<(), String> {
        let replayed = match input {
            QueuedInput::Event { event } => self.replay_input(event.clone(), replay),
            QueuedInput::Edit { command } => self.replay_edit_command(*command, replay),
        };
        replayed.map(drop).map_err(|err| err.to_string())
    }

    fn is_open(&self) -> bool {
        self.client().is_open()
    }

    fn confirm(&self) -> bool {
        self.client().wait_resolved(CONFIRM_WAIT).is_ok()
    }

    fn finalize(&self, handover_nonce: u64) -> Result<(), String> {
        self.finalize_handover_replay(handover_nonce)
            .map_err(|err| err.to_string())
    }

    fn into_host_view(self: Box<Self>) -> Option<HostView> {
        Some(*self)
    }
}

/// A frame that was actually read and has pixels: non-zero size and a whole BGRA buffer.
#[must_use]
pub fn rendered(frame: &FrameSnapshot) -> bool {
    let expected = u64::from(frame.width) * u64::from(frame.height) * 4;
    frame.width > 0
        && frame.height > 0
        && !frame.bgra.is_empty()
        && u64::try_from(frame.bgra.len()).is_ok_and(|len| len == expected)
}

/// Why the new copy goes without a live observer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObserverFallback {
    /// No host runs.
    NoHost,
    /// The running host is not the one `offer.json` names.
    Mismatch,
    /// The running host is of another build, which this copy cannot talk to.
    OtherBuild,
    /// The host could not be asked: it is busy, starting or leaving, or the connection failed.
    Failed(String),
}

impl ObserverFallback {
    /// Whether the host may answer when it is asked again. It says nothing about its pages.
    #[must_use]
    pub fn may_answer_later(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

/// What a commit did with the handed-over pages.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PromoteReport {
    /// Pages now controlled by this copy.
    pub promoted: Vec<PageId>,
    /// Pages the host no longer held (closed meanwhile): safely skipped.
    pub unknown: Vec<PageId>,
    /// Pages that could not be promoted.
    pub failed: Vec<PageId>,
}

/// The new copy's observer session.
pub struct ObserverSession {
    host: Arc<dyn ObserverHost>,
    incarnation: ProcessIncarnation,
    pages: HashMap<PageId, Box<dyn ObservedPage>>,
    read_only_ended: bool,
    promoted: HashSet<PageId>,
    /// Replay ids already sent, so a second drain sends only what came since.
    replayed: HashSet<ReplayId>,
    finalized: bool,
}

impl ObserverSession {
    /// Connects read-only and observes `visible`, only when the running host is `offered`.
    /// Pages that cannot be observed are left out (their place stays empty).
    ///
    /// # Errors
    ///
    /// Why the new copy observes no surface.
    pub fn open(
        host: Arc<dyn ObserverHost>,
        offered: ProcessIncarnation,
        visible: &[PageId],
    ) -> Result<Self, ObserverFallback> {
        let running = host.connect_read_only()?;
        if running != offered {
            return Err(ObserverFallback::Mismatch);
        }
        let mut session = Self {
            host,
            incarnation: offered,
            pages: HashMap::new(),
            read_only_ended: false,
            promoted: HashSet::new(),
            replayed: HashSet::new(),
            finalized: false,
        };
        for page in visible {
            if let Err(err) = session.observe(*page) {
                log::info!("handover: page {} is not observed: {err:?}", page.0);
            }
        }
        Ok(session)
    }

    /// Observes `page` as well, in this host only: a page that shows since the session opened.
    /// Returns whether it is observed now.
    pub fn watch(&mut self, page: PageId) -> bool {
        self.observe(page).is_ok()
    }

    fn observe(&mut self, page: PageId) -> Result<(), ObserveError> {
        if self.pages.contains_key(&page) {
            return Ok(());
        }
        let observed = self.host.observe(self.incarnation, page)?;
        self.pages.insert(page, observed);
        Ok(())
    }

    /// The host the session observes.
    #[must_use]
    pub fn incarnation(&self) -> ProcessIncarnation {
        self.incarnation
    }

    /// Whether `page` is observed.
    #[must_use]
    pub fn observes(&self, page: PageId) -> bool {
        self.pages.contains_key(&page)
    }

    /// The pages observed.
    #[must_use]
    pub fn observed_pages(&self) -> Vec<PageId> {
        self.pages.keys().copied().collect()
    }

    /// The newest rendered frame of `page`: read from its ring and non-empty. Never inferred
    /// from a generation.
    #[must_use]
    pub fn rendered_frame(&self, page: PageId) -> Option<FrameSnapshot> {
        self.pages.get(&page)?.latest_frame().filter(rendered)
    }

    /// Waits at most `wait` for a rendered frame of `page`.
    #[must_use]
    pub fn await_rendered_frame(
        &self,
        page: PageId,
        wait: Duration,
        poll: Duration,
    ) -> Option<FrameSnapshot> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(frame) = self.rendered_frame(page) {
                return Some(frame);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(poll);
        }
    }

    /// Stops observing `page` (its place stays empty until the surface mounts).
    pub fn drop_page(&mut self, page: PageId) {
        self.pages.remove(&page);
    }

    /// Lifts read-only mode once, then takes control of `pages` (observing any not yet
    /// observed, in this host only). A page the host no longer holds is skipped.
    pub fn promote(&mut self, pages: &[PageId]) -> PromoteReport {
        let mut report = PromoteReport::default();
        if !self.read_only_ended {
            if let Err(err) = self.host.end_read_only_for_commit() {
                log::warn!("handover: could not end read-only mode: {err}");
                report.failed.extend_from_slice(pages);
                return report;
            }
            self.read_only_ended = true;
        }
        for page in pages {
            if self.promoted.contains(page) {
                report.promoted.push(*page);
                continue;
            }
            match self.observe(*page) {
                Ok(()) => {}
                Err(ObserveError::UnknownPage) => {
                    report.unknown.push(*page);
                    continue;
                }
                Err(err) => {
                    log::warn!("handover: page {} could not be observed: {err:?}", page.0);
                    report.failed.push(*page);
                    continue;
                }
            }
            let promoted = self.pages.get(page).map(|observed| observed.promote());
            match promoted {
                Some(Ok(())) => {
                    self.promoted.insert(*page);
                    report.promoted.push(*page);
                }
                Some(Err(ObserveError::UnknownPage)) => {
                    self.pages.remove(page);
                    report.unknown.push(*page);
                }
                Some(Err(err)) => {
                    log::warn!("handover: page {} could not be promoted: {err:?}", page.0);
                    report.failed.push(*page);
                }
                None => report.failed.push(*page),
            }
        }
        report
    }

    /// Lets go of every page without closing one, promoted or not: the outgoing app takes them
    /// back. Nothing is promoted or replayed after it.
    pub fn give_back(&mut self) {
        self.promoted.clear();
        for (_, page) in self.pages.drain() {
            // A promoted view would close its page when it is dropped.
            if let Some(view) = page.into_host_view() {
                view.detach();
            }
        }
    }

    /// Replays `records` on the promoted pages, each replay id once per session (the host
    /// dedups them across sessions). What follows an input that could not be sent waits with it, so
    /// the order holds. Returns how many were sent.
    pub fn replay(&mut self, records: &[QueuedRecord]) -> usize {
        let mut sent = 0;
        let mut stuck = HashSet::new();
        for record in records {
            if self.replayed.contains(&record.replay) {
                continue;
            }
            let page = record.page_id();
            if !self.promoted.contains(&page) || stuck.contains(&page) {
                continue;
            }
            let Some(observed) = self.pages.get(&page) else {
                continue;
            };
            match observed.replay(&record.input, record.replay) {
                Ok(()) => {
                    self.replayed.insert(record.replay);
                    sent += 1;
                }
                // What was for a page that closed is moot.
                Err(_) if !observed.is_open() => {}
                Err(err) => {
                    log::warn!("handover: a queued input was not replayed: {err}");
                    stuck.insert(page);
                }
            }
        }
        sent
    }

    /// Whether every one of `records` for a promoted page that is still open reached the host,
    /// which resolved it.
    #[must_use]
    pub fn delivered(&self, records: &[QueuedRecord]) -> bool {
        let open = |page: &PageId| {
            let observed = self
                .pages
                .get(page)
                .filter(|_| self.promoted.contains(page));
            observed.filter(|observed| observed.is_open())
        };
        let sent = records.iter().all(|record| {
            open(&record.page_id()).is_none() || self.replayed.contains(&record.replay)
        });
        sent && self
            .promoted
            .iter()
            .filter_map(open)
            .all(|page| page.confirm() || !page.is_open())
    }

    /// Lets the host forget the handover's replay ids on every promoted page. Called once the
    /// old process has exited (never before this copy won `outcome.json`).
    pub fn finalize(&mut self, handover_nonce: u64) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        for page in &self.promoted {
            if let Some(observed) = self.pages.get(page)
                && let Err(err) = observed.finalize(handover_nonce)
            {
                log::debug!("handover: page {} kept its replay ids: {err}", page.0);
            }
        }
    }

    /// Whether [`Self::finalize`] ran.
    #[must_use]
    pub fn finalized(&self) -> bool {
        self.finalized
    }

    /// The promoted pages.
    #[must_use]
    pub fn promoted_pages(&self) -> Vec<PageId> {
        self.promoted.iter().copied().collect()
    }

    /// Hands the promoted views to the registry for the surfaces that mount next; observers
    /// that were never promoted detach (dropping an observer leaves the page to its controller).
    pub fn publish_promoted_views(mut self) {
        let mut views = HashMap::new();
        for page in std::mem::take(&mut self.promoted) {
            if let Some(view) = self
                .pages
                .remove(&page)
                .and_then(ObservedPage::into_host_view)
            {
                views.insert(page, view);
            }
        }
        *registry() = Some(Promoted {
            incarnation: self.incarnation,
            views,
        });
    }
}

impl std::fmt::Debug for ObserverSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObserverSession")
            .field("incarnation", &self.incarnation)
            .field("observed", &self.pages.keys().collect::<Vec<_>>())
            .field("promoted", &self.promoted)
            .field("finalized", &self.finalized)
            .finish_non_exhaustive()
    }
}

struct Promoted {
    incarnation: ProcessIncarnation,
    views: HashMap<PageId, HostView>,
}

#[cfg(not(any(test, feature = "test-support")))]
static PROMOTED: Mutex<Option<Promoted>> = Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Each test is an app of its own.
    static PROMOTED: std::cell::Cell<&'static Mutex<Option<Promoted>>> =
        std::cell::Cell::new(Box::leak(Box::default()));
}

/// Makes the thread that calls the result work on this thread's promoted views.
#[cfg(any(test, feature = "test-support"))]
pub fn share_for_test() -> impl FnOnce() + Send {
    let promoted = PROMOTED.get();
    move || PROMOTED.set(promoted)
}

fn registry() -> std::sync::MutexGuard<'static, Option<Promoted>> {
    #[cfg(any(test, feature = "test-support"))]
    let registry = PROMOTED.get();
    #[cfg(not(any(test, feature = "test-support")))]
    let registry = &PROMOTED;
    registry.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The view a handover promoted for `page` in host `incarnation`, taken once: a surface that
/// gets it reuses the page without a second attach.
#[must_use]
pub fn take_promoted_view(incarnation: ProcessIncarnation, page: PageId) -> Option<HostView> {
    let mut registry = registry();
    let promoted = registry.as_mut()?;
    if promoted.incarnation != incarnation {
        return None;
    }
    promoted.views.remove(&page)
}

/// Lets go of the promoted view of `page`, which no surface will take: the page stays in the
/// host, which closes it once nobody holds it.
pub fn release_promoted_view(page: PageId) {
    let view = registry()
        .as_mut()
        .and_then(|promoted| promoted.views.remove(&page));
    if let Some(view) = view {
        view.detach();
    }
}

/// Whether a promoted view for `page` waits for its surface.
#[must_use]
pub fn has_promoted_view(page: PageId) -> bool {
    registry()
        .as_ref()
        .is_some_and(|promoted| promoted.views.contains_key(&page))
}

/// Lets go of the promoted views no surface took, leaving their pages in the host.
pub fn release_unclaimed_views() {
    if let Some(promoted) = registry().take() {
        for (_, view) in promoted.views {
            view.detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_web_proto::{InputEvent, KeyPhase, Modifiers};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// What the fake host saw, shared by its pages. Replay ids dedup as the host's do.
    #[derive(Default)]
    struct Log {
        frames: Mutex<HashMap<u64, FrameSnapshot>>,
        attaches: Mutex<Vec<u64>>,
        promoted: Mutex<Vec<u64>>,
        applied: Mutex<Vec<(u64, ReplayId, QueuedInput)>>,
        seen: Mutex<HashSet<(u64, ReplayId)>>,
        finalized: Mutex<Vec<u64>>,
        read_only_ended: AtomicBool,
        /// Pages that closed after they were observed.
        closed: Mutex<HashSet<u64>>,
    }

    struct FakeHost {
        incarnation: Option<ProcessIncarnation>,
        known: HashSet<u64>,
        log: Arc<Log>,
    }

    struct FakePage {
        page: u64,
        log: Arc<Log>,
    }

    impl ObservedPage for FakePage {
        fn latest_frame(&self) -> Option<FrameSnapshot> {
            self.log
                .frames
                .lock()
                .expect("frames")
                .get(&self.page)
                .cloned()
        }
        fn promote(&self) -> Result<(), ObserveError> {
            if self.log.closed.lock().expect("closed").contains(&self.page) {
                return Err(ObserveError::UnknownPage);
            }
            if !self.log.read_only_ended.load(Ordering::Acquire) {
                return Err(ObserveError::Failed("NotController".into()));
            }
            self.log.promoted.lock().expect("promoted").push(self.page);
            Ok(())
        }
        fn replay(&self, input: &QueuedInput, replay: ReplayId) -> Result<(), String> {
            if self
                .log
                .seen
                .lock()
                .expect("seen")
                .insert((self.page, replay))
            {
                self.log
                    .applied
                    .lock()
                    .expect("applied")
                    .push((self.page, replay, input.clone()));
            }
            Ok(())
        }
        fn is_open(&self) -> bool {
            true
        }
        fn confirm(&self) -> bool {
            true
        }
        fn finalize(&self, _nonce: u64) -> Result<(), String> {
            self.log
                .finalized
                .lock()
                .expect("finalized")
                .push(self.page);
            Ok(())
        }
        fn into_host_view(self: Box<Self>) -> Option<HostView> {
            None
        }
    }

    impl ObserverHost for FakeHost {
        fn connect_read_only(&self) -> Result<ProcessIncarnation, ObserverFallback> {
            self.incarnation.ok_or(ObserverFallback::NoHost)
        }
        fn observe(
            &self,
            expected: ProcessIncarnation,
            page: PageId,
        ) -> Result<Box<dyn ObservedPage>, ObserveError> {
            if Some(expected) != self.incarnation {
                return Err(ObserveError::IncarnationChanged);
            }
            if !self.known.contains(&page.0) {
                return Err(ObserveError::UnknownPage);
            }
            self.log.attaches.lock().expect("attaches").push(page.0);
            Ok(Box::new(FakePage {
                page: page.0,
                log: Arc::clone(&self.log),
            }))
        }
        fn end_read_only_for_commit(&self) -> Result<(), String> {
            self.log.read_only_ended.store(true, Ordering::Release);
            Ok(())
        }
    }

    const HOST: ProcessIncarnation = ProcessIncarnation {
        pid: 77,
        start_time_us: 1234,
    };

    fn host(known: &[u64]) -> (Arc<FakeHost>, Arc<Log>) {
        let log = Arc::new(Log::default());
        (
            Arc::new(FakeHost {
                incarnation: Some(HOST),
                known: known.iter().copied().collect(),
                log: Arc::clone(&log),
            }),
            log,
        )
    }

    fn frame(generation: u64, width: u32, height: u32) -> FrameSnapshot {
        FrameSnapshot {
            generation,
            width,
            height,
            bgra: vec![255; (width * height * 4) as usize],
        }
    }

    fn record(page: u64, seq: u64) -> QueuedRecord {
        QueuedRecord {
            page,
            replay: ReplayId {
                handover_nonce: 42,
                seq,
            },
            input: QueuedInput::Event {
                event: InputEvent::Key {
                    phase: KeyPhase::Down,
                    key_code: 65,
                    text: None,
                    modifiers: Modifiers::default(),
                },
            },
        }
    }

    #[test]
    fn handover_ready_needs_a_read_nonempty_frame_not_a_generation() {
        let (host, log) = host(&[1]);
        let session = ObserverSession::open(host, HOST, &[PageId(1)]).expect("observed");
        // The ring starts at generation 1 before any frame: an empty frame is not rendered.
        log.frames.lock().expect("frames").insert(
            1,
            FrameSnapshot {
                generation: 1,
                width: 0,
                height: 0,
                bgra: Vec::new(),
            },
        );
        assert!(
            session
                .await_rendered_frame(
                    PageId(1),
                    Duration::from_millis(30),
                    Duration::from_millis(5)
                )
                .is_none(),
            "generation > 0 with no pixels never counts"
        );
        // A truncated buffer is not a rendered frame either.
        let mut short = frame(2, 4, 4);
        short.bgra.truncate(8);
        log.frames.lock().expect("frames").insert(1, short);
        assert!(session.rendered_frame(PageId(1)).is_none());
        log.frames.lock().expect("frames").insert(1, frame(3, 4, 2));
        let painted = session
            .await_rendered_frame(PageId(1), OBSERVER_FRAME_WAIT, OBSERVER_FRAME_POLL)
            .expect("a rendered frame");
        assert_eq!((painted.width, painted.height), (4, 2));
    }

    #[test]
    fn handover_observer_falls_back_to_png_for_another_host() {
        let (host, _log) = host(&[1]);
        let other = ProcessIncarnation {
            pid: 77,
            start_time_us: 999,
        };
        assert_eq!(
            ObserverSession::open(host, other, &[PageId(1)]).err(),
            Some(ObserverFallback::Mismatch)
        );
        let none = Arc::new(FakeHost {
            incarnation: None,
            known: HashSet::new(),
            log: Arc::new(Log::default()),
        });
        assert_eq!(
            ObserverSession::open(none, HOST, &[]).err(),
            Some(ObserverFallback::NoHost)
        );
    }

    #[test]
    fn handover_commit_promotes_once_without_a_second_attach_and_skips_unknown_pages() {
        let (host, log) = host(&[1, 2]);
        let mut session = ObserverSession::open(host, HOST, &[PageId(1)]).expect("observed");
        let report = session.promote(&[PageId(1), PageId(2), PageId(3)]);
        assert_eq!(report.promoted, vec![PageId(1), PageId(2)]);
        assert_eq!(
            report.unknown,
            vec![PageId(3)],
            "a closed page is skipped safely"
        );
        assert_eq!(
            *log.attaches.lock().expect("attaches"),
            vec![1, 2],
            "page 1 is reused, page 2 observed once"
        );
        // Promoting again (the cutover after the commit) attaches nothing new.
        session.promote(&[PageId(1), PageId(2)]);
        assert_eq!(log.attaches.lock().expect("attaches").len(), 2);
        assert_eq!(log.promoted.lock().expect("promoted").len(), 2);
        assert!(!session.finalized());
        session.finalize(42);
        session.finalize(42);
        assert_eq!(log.finalized.lock().expect("finalized").len(), 2);
    }

    #[test]
    fn key_contract_handover_replays_whole_char_and_edit_once_in_order() {
        use crate::handover_queue::{self, Capture};
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("private channel");
        let page = PageId(7);
        handover_queue::start_capture(Capture {
            dir: dir.path().to_owned(),
            handover_nonce: 42,
            pages: HashSet::from([page.0]),
        });
        let mut ks = gpui_kit::Keystroke {
            key: "a".into(),
            key_char: Some("😀".into()),
            modifiers: Default::default(),
        };
        assert!(handover_queue::capture_keystroke(page, &ks, true));
        assert!(handover_queue::capture_keystroke(page, &ks, false));
        ks.key = "v".into();
        ks.key_char = Some("v".into());
        ks.modifiers.platform = true;
        assert!(handover_queue::capture_keystroke(page, &ks, true));
        let mut records = Vec::new();
        handover_queue::deliver_and_end(dir.path(), |queued| {
            records = queued.to_vec();
            true
        })
        .expect("drain");
        let (host, log) = host(&[page.0]);
        let mut session = ObserverSession::open(host, HOST, &[page]).expect("observed");
        session.promote(&[page]);
        assert_eq!(session.replay(&records), 4);
        assert_eq!(session.replay(&records), 0);
        let applied = log.applied.lock().expect("applied");
        assert_eq!(
            applied.iter().map(|(_, id, _)| id.seq).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        let key = |phase, text| QueuedInput::Event {
            event: InputEvent::Key {
                phase,
                key_code: 65,
                text,
                modifiers: Modifiers::default(),
            },
        };
        assert_eq!(applied[0].2, key(KeyPhase::Down, None));
        assert_eq!(applied[1].2, key(KeyPhase::Char, Some("😀".into())));
        assert_eq!(applied[2].2, key(KeyPhase::Up, None));
        assert_eq!(
            applied[3].2,
            QueuedInput::Edit {
                command: conn_web_proto::EditCommand::Paste
            }
        );
    }

    #[test]
    fn handover_replay_sends_each_id_once_and_host_dedup_survives_a_crash() {
        let (host, log) = host(&[1]);
        let mut session = ObserverSession::open(
            Arc::clone(&host) as Arc<dyn ObserverHost>,
            HOST,
            &[PageId(1)],
        )
        .expect("observed");
        session.promote(&[PageId(1)]);
        assert_eq!(session.replay(&[record(1, 1), record(1, 2)]), 2);
        // The cutover drain sends only what came since.
        assert_eq!(
            session.replay(&[record(1, 1), record(1, 2), record(1, 3)]),
            1
        );
        // The guest crashes before `outcome.json`: the outgoing app rolls back and replays the
        // whole queue with the same ids. The host applies each id once.
        drop(session);
        let rollback = FakePage {
            page: 1,
            log: Arc::clone(&log),
        };
        for record in [record(1, 1), record(1, 2), record(1, 3), record(1, 4)] {
            rollback
                .replay(&record.input, record.replay)
                .expect("replay");
        }
        let applied: Vec<u64> = log
            .applied
            .lock()
            .expect("applied")
            .iter()
            .map(|(_, id, _)| id.seq)
            .collect();
        assert_eq!(
            applied,
            vec![1, 2, 3, 4],
            "every input applied exactly once"
        );
    }

    #[test]
    fn a_page_that_closes_after_it_was_observed_is_unknown_not_failed() {
        let (host, log) = host(&[1, 2]);
        let mut session =
            ObserverSession::open(host, HOST, &[PageId(1), PageId(2)]).expect("observed");
        log.closed.lock().expect("closed").insert(1);
        let report = session.promote(&[PageId(1), PageId(2)]);
        assert_eq!(report.promoted, vec![PageId(2)]);
        assert_eq!(report.unknown, vec![PageId(1)]);
        assert!(report.failed.is_empty());
        // Given back, the session holds and replays nothing.
        session.give_back();
        assert!(session.promoted_pages().is_empty() && session.observed_pages().is_empty());
        assert_eq!(session.replay(&[record(2, 1)]), 0);
    }

    #[test]
    fn handover_promote_needs_read_only_lifted_first() {
        let (host, log) = host(&[1]);
        let mut session = ObserverSession::open(host, HOST, &[PageId(1)]).expect("observed");
        assert!(!log.read_only_ended.load(Ordering::Acquire));
        let report = session.promote(&[PageId(1)]);
        assert!(log.read_only_ended.load(Ordering::Acquire));
        assert_eq!(report.promoted, vec![PageId(1)]);
        assert!(report.failed.is_empty());
    }
}
