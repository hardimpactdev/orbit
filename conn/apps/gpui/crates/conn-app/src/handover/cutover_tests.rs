use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use conn_panel_browser::handover_observer::{PageId, ReplayId};
use conn_panel_browser::handover_queue::{self, QueuedInput};

use super::*;
use crate::handover::{
    INCOMING_LOCK, Started, channel_dir, create_channel, hold_lock, process_matches, terminate,
};

const POLL: Duration = Duration::from_millis(5);
const NONCE: u64 = 0xfeed;

fn channel() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = channel_dir(temp.path(), 7, "c0");
    create_channel(&dir).expect("create");
    (temp, dir)
}

fn key(code: u32) -> QueuedInput {
    QueuedInput::Event {
        event: conn_web::host_runtime::key_input(&conn_web::KeyEvent {
            kind: conn_web::KeyEventKind::RawKeyDown,
            windows_key_code: i32::try_from(code).unwrap_or(0),
            ..Default::default()
        }),
    }
}

fn queue(dir: &Path, page: u64, code: u32) -> ReplayId {
    handover_queue::append(dir, NONCE, PageId(page), &key(code)).expect("append")
}

/// The host, as far as replays go: each `(page, replay id)` applies once, across controllers.
#[derive(Default)]
struct Host {
    seen: Mutex<HashSet<(u64, ReplayId)>>,
    applied: Mutex<Vec<(u64, u64)>>,
    promoted: Mutex<Vec<u64>>,
    reclaimed: Mutex<usize>,
    finalized: Mutex<usize>,
}

impl Host {
    fn apply(&self, records: &[QueuedRecord]) {
        for record in records {
            if self
                .seen
                .lock()
                .expect("seen")
                .insert((record.page, record.replay))
            {
                self.applied
                    .lock()
                    .expect("applied")
                    .push((record.page, record.replay.seq));
            }
        }
    }

    fn applied_seqs(&self) -> Vec<u64> {
        self.applied
            .lock()
            .expect("applied")
            .iter()
            .map(|(_, seq)| *seq)
            .collect()
    }
}

struct Guest(Arc<Host>);

impl GuestPages for Guest {
    fn promote(&mut self, pages: &[u64]) -> bool {
        self.0
            .promoted
            .lock()
            .expect("promoted")
            .extend_from_slice(pages);
        true
    }
    fn give_back(&mut self) {
        self.0.promoted.lock().expect("promoted").clear();
    }
    fn replay(&mut self, records: &[QueuedRecord]) {
        self.0.apply(records);
    }
}

struct Outgoing(Arc<Host>);

impl OutgoingPages for Outgoing {
    fn take_back(&self) -> bool {
        *self.0.reclaimed.lock().expect("reclaimed") += 1;
        true
    }
    fn deliver(&self, records: &[QueuedRecord]) -> bool {
        self.0.apply(records);
        true
    }
    fn finalize(&self, _nonce: u64) {
        *self.0.finalized.lock().expect("finalized") += 1;
    }
}

fn go_with_pages(pages: &[u64]) -> Go {
    Go {
        handover_nonce: NONCE,
        pages: pages
            .iter()
            .map(|page| HandoverPageBinding {
                owner: PageOwner::BrowserTab { tab: *page },
                page: *page,
                focused: false,
                visible: true,
            })
            .collect(),
        ..Go::default()
    }
}

fn me() -> Started {
    own_identity()
}

#[test]
fn handover_outcome_is_published_once_by_hard_link() {
    let (_temp, dir) = channel();
    assert_eq!(
        publish_outcome(&dir, OutcomeKind::CutoverComplete).expect("publish"),
        Published::Won
    );
    assert_eq!(
        publish_outcome(&dir, OutcomeKind::Cancel).expect("publish"),
        Published::Lost(Some(Outcome {
            kind: OutcomeKind::CutoverComplete,
            pid: std::process::id(),
        }))
    );
    assert_eq!(
        read_outcome(&dir).map(|outcome| outcome.kind),
        Some(OutcomeKind::CutoverComplete),
        "the first outcome is immutable"
    );
    let leftovers = std::fs::read_dir(&dir)
        .expect("dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0, "no temporary file is left");
}

#[test]
fn handover_commit_then_cutover_wins_and_the_outgoing_app_quits_detached() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    // Keys typed after the freeze, before the commit, wait in the queue.
    queue(&dir, 1, 65);
    let host = Arc::new(Host::default());
    let guest_dir = dir.clone();
    let guest_host = Arc::clone(&host);
    let guest = std::thread::spawn(move || {
        let mut pages = Guest(guest_host);
        assert_eq!(guest_commit(&guest_dir, &mut pages), CommitStep::Done);
        guest_cutover(&guest_dir, &mut pages, &|| false, POLL)
    });
    let mut quiesced = 0;
    let end = outgoing_after_go(
        &dir,
        me(),
        &|_| true,
        &mut || {
            quiesced += 1;
            // The outgoing app's last captured key, flushed before it says quiesced.
            queue(&dir, 1, 66);
        },
        Duration::from_secs(3),
        POLL,
    );
    assert_eq!(guest.join().expect("guest"), CutoverResult::Won);
    assert_eq!(end, OutgoingEnd::QuitDetach);
    assert_eq!(quiesced, 1);
    assert_eq!(
        host.applied_seqs(),
        vec![1, 2],
        "both keys replayed once, in order"
    );
    // The outgoing app captures until it has exited, and so does the new copy.
    queue(&dir, 1, 67);
    let mut pages = Guest(Arc::clone(&host));
    follow_queue(&dir, &mut pages);
    follow_queue(&dir, &mut pages);
    assert_eq!(
        host.applied_seqs(),
        vec![1, 2, 3],
        "nothing typed since is lost"
    );
}

#[test]
fn handover_single_absolute_cutover_deadline_cancels_a_suspended_guest() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    let host = Arc::new(Host::default());
    // The guest says DONE, then is suspended: it never runs its cutover.
    assert_eq!(
        guest_commit(&dir, &mut Guest(Arc::clone(&host))),
        CommitStep::Done
    );
    let started = Instant::now();
    let mut quiesced = 0;
    let end = outgoing_after_go(
        &dir,
        me(),
        &|_| true,
        &mut || quiesced += 1,
        Duration::from_secs(3),
        POLL,
    );
    let waited = started.elapsed();
    assert_eq!(end, OutgoingEnd::Rollback { retire_guest: true });
    assert_eq!(quiesced, 1, "the quiesced wait runs once");
    assert!(
        waited >= CUTOVER_TIMEOUT && waited < CUTOVER_TIMEOUT * 2,
        "one absolute deadline, never restarted: {waited:?}"
    );
    assert_eq!(
        read_outcome(&dir).map(|outcome| outcome.kind),
        Some(OutcomeKind::Cancel)
    );
    // Resumed late, the guest loses and never enables live input.
    assert_eq!(
        guest_cutover(&dir, &mut Guest(host), &|| false, POLL),
        CutoverResult::Lost
    );
}

#[test]
fn handover_cas_never_signals_a_guest_that_won_even_on_commit_lock_timeout() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    let host = Arc::new(Host::default());
    let mut pages = Guest(Arc::clone(&host));
    assert_eq!(guest_commit(&dir, &mut pages), CommitStep::Done);
    write_message(&dir, OUTGOING_QUIESCED, &Pid { pid: 1 }).expect("quiesced");
    assert_eq!(
        guest_cutover(&dir, &mut pages, &|| false, POLL),
        CutoverResult::Won
    );
    // The guest is stopped while it holds the commit lock again.
    let stopped = CommitLock::take(&dir, COMMIT_LOCK_WAIT).expect("lock");
    let started = Instant::now();
    let end = outgoing_after_go(
        &dir,
        me(),
        &|_| true,
        &mut || panic!("no quiesce without a verified DONE look"),
        Duration::ZERO,
        POLL,
    );
    assert!(
        started.elapsed() < DONE_CHECK_WAIT * 3,
        "the lock wait is bounded"
    );
    assert_eq!(
        end,
        OutgoingEnd::QuitDetach,
        "a guest that won cutover_complete is never signalled"
    );
    drop(stopped);
    // Had it died meanwhile, this app reclaims instead of also quitting.
    assert_eq!(
        resolve_cancel(&dir, Some(me()), &|_| false),
        OutgoingEnd::Rollback {
            retire_guest: false
        }
    );
}

#[test]
fn handover_crash_before_outcome_keeps_dedup_so_rollback_replays_once() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    queue(&dir, 1, 65);
    queue(&dir, 1, 66);
    let host = Arc::new(Host::default());
    // The guest replays both keys in its commit, then crashes before `outcome.json`.
    assert_eq!(
        guest_commit(&dir, &mut Guest(Arc::clone(&host))),
        CommitStep::Done
    );
    queue(&dir, 1, 67);
    assert_eq!(
        resolve_cancel(&dir, Some(me()), &|_| false),
        OutgoingEnd::Rollback { retire_guest: true }
    );
    assert!(give_back(&dir, &Outgoing(Arc::clone(&host)), NONCE, POLL));
    assert_eq!(
        host.applied_seqs(),
        vec![1, 2, 3],
        "each key applied exactly once"
    );
    assert_eq!(*host.reclaimed.lock().expect("reclaimed"), 1);
    assert_eq!(*host.finalized.lock().expect("finalized"), 1);
}

#[test]
fn handover_pre_seal_offer_refresh_recovers_new_pages_on_pre_go_crash() {
    let (_temp, dir) = channel();
    let mut offer = Offer {
        outgoing: me(),
        cef_host_incarnation: Some(HostIncarnation {
            pid: 9,
            start_time_us: 99,
        }),
        handover_nonce: NONCE,
        pages: go_with_pages(&[1]).pages,
        group_windows: None,
        profile: None,
    };
    write_message(&dir, OFFER, &offer).expect("offer");
    // Right before sealing: a new tab and a switched focus.
    offer.pages = go_with_pages(&[1, 2]).pages;
    offer.pages[1].focused = true;
    write_message(&dir, OFFER, &offer).expect("refresh");
    queue(&dir, 2, 65);
    // The outgoing app dies before GO.
    let host = Arc::new(Host::default());
    assert_eq!(
        guest_takeover(&dir, &mut Guest(Arc::clone(&host))),
        CutoverResult::Won
    );
    assert_eq!(*host.promoted.lock().expect("promoted"), vec![1, 2]);
    assert_eq!(host.applied_seqs(), vec![1]);
    assert_eq!(
        read_outcome(&dir).map(|outcome| outcome.kind),
        Some(OutcomeKind::CutoverComplete)
    );
    // A second copy (or a late outgoing cancel) cannot take it again.
    assert_eq!(guest_takeover(&dir, &mut Guest(host)), CutoverResult::Lost);
}

#[test]
fn handover_refused_commit_keeps_the_queue_for_rollback() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    queue(&dir, 1, 65);
    assert_eq!(
        publish_outcome(&dir, OutcomeKind::Cancel).expect("cancel"),
        Published::Won
    );
    let host = Arc::new(Host::default());
    assert_eq!(
        guest_commit(&dir, &mut Guest(Arc::clone(&host))),
        CommitStep::Refused
    );
    assert!(host.applied_seqs().is_empty());
    assert!(dir.exists(), "a refused guest never deletes the channel");
    assert_eq!(
        queue(&dir, 1, 66),
        ReplayId {
            handover_nonce: NONCE,
            seq: 2
        }
    );
    assert!(give_back(&dir, &Outgoing(Arc::clone(&host)), NONCE, POLL));
    assert_eq!(host.applied_seqs(), vec![1, 2]);
}

#[test]
fn handover_guest_without_go_cannot_commit() {
    let (_temp, dir) = channel();
    let host = Arc::new(Host::default());
    assert_eq!(guest_commit(&dir, &mut Guest(host)), CommitStep::Refused);
    assert!(read_file(&dir, DONE).is_none());
}

#[test]
fn handover_verified_identity_never_matches_a_reused_pid() {
    // An unknown start time never verifies: the outgoing app aborts before sealing.
    assert!(!verified_alive(Started {
        pid: std::process::id(),
        start_time: 0
    }));
    assert!(verified_alive(me()));
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .expect("child");
    let pid = child.id();
    let real = Started {
        pid,
        start_time: crate::handover::process_start_time(pid).expect("start time"),
    };
    let reused = Started {
        start_time: real.start_time + 1,
        ..real
    };
    assert!(process_matches(real));
    assert!(!process_matches(reused));
    terminate(reused, true);
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        child.try_wait().expect("wait").is_none(),
        "a pid whose start time differs is never signalled"
    );
    terminate(real, false);
    let status = child.wait().expect("wait");
    assert!(!status.success(), "the verified process got SIGTERM");
}

#[test]
fn handover_retire_waits_for_the_guest_lock_without_signalling_unverified() {
    let (_temp, dir) = channel();
    let held = hold_lock(&dir, INCOMING_LOCK).expect("lock");
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(held);
    });
    let unverified = Started {
        pid: std::process::id(),
        start_time: 0,
    };
    assert!(retire_guest(&dir, Some(unverified), true, POLL));
    releaser.join().expect("releaser");
}

#[test]
fn handover_offer_and_started_tolerate_missing_fields() {
    assert_eq!(
        serde_json::from_str::<Offer>("{}").expect("offer"),
        Offer::default()
    );
    assert_eq!(
        serde_json::from_str::<Started>(r#"{"pid":5}"#).expect("started"),
        Started {
            pid: 5,
            start_time: 0
        }
    );
    let binding: HandoverPageBinding = serde_json::from_str(
        r#"{"owner":{"kind":"panel","owner_panel_key":"t\u001fpr"},"page":3}"#,
    )
    .expect("binding");
    assert!(!binding.focused && !binding.visible);
    assert_eq!(
        binding.owner,
        PageOwner::Panel {
            owner_panel_key: "t\u{1f}pr".into()
        }
    );
}

// ---- All pages or none --------------------------------------------------------------------------

/// A browser host with three pages, as a real [`ObserverSession`] sees it: who controls each, what
/// input it took, and which one refuses the new copy.
///
/// [`ObserverSession`]: conn_panel_browser::handover_observer::ObserverSession
#[derive(Default)]
struct PagesHost {
    inner: Host,
    controller: Mutex<std::collections::HashMap<u64, &'static str>>,
    refuses: Option<u64>,
    closed: Mutex<HashSet<u64>>,
}

const REAL_HOST: conn_web::ipc::ProcessIncarnation = conn_web::ipc::ProcessIncarnation {
    pid: 9,
    start_time_us: 99,
};

struct HostPages(Arc<PagesHost>);
struct HostPage(u64, Arc<PagesHost>);

impl conn_panel_browser::handover_observer::ObserverHost for HostPages {
    fn connect_read_only(
        &self,
    ) -> Result<
        conn_web::ipc::ProcessIncarnation,
        conn_panel_browser::handover_observer::ObserverFallback,
    > {
        Ok(REAL_HOST)
    }
    fn observe(
        &self,
        _expected: conn_web::ipc::ProcessIncarnation,
        page: PageId,
    ) -> Result<
        Box<dyn conn_panel_browser::handover_observer::ObservedPage>,
        conn_panel_browser::handover_observer::ObserveError,
    > {
        if self.0.closed.lock().expect("closed").contains(&page.0) {
            return Err(conn_panel_browser::handover_observer::ObserveError::UnknownPage);
        }
        Ok(Box::new(HostPage(page.0, Arc::clone(&self.0))))
    }
    fn end_read_only_for_commit(&self) -> Result<(), String> {
        Ok(())
    }
}

impl conn_panel_browser::handover_observer::ObservedPage for HostPage {
    fn latest_frame(&self) -> Option<conn_web::FrameSnapshot> {
        None
    }
    fn promote(&self) -> Result<(), conn_panel_browser::handover_observer::ObserveError> {
        use conn_panel_browser::handover_observer::ObserveError;
        if self.1.refuses == Some(self.0) {
            return Err(ObserveError::Failed("Timeout".into()));
        }
        if self.1.closed.lock().expect("closed").contains(&self.0) {
            return Err(ObserveError::UnknownPage);
        }
        let mut controller = self.1.controller.lock().expect("controller");
        controller.insert(self.0, "new");
        Ok(())
    }
    fn replay(&self, input: &QueuedInput, replay: ReplayId) -> Result<(), String> {
        self.1.inner.apply(&[QueuedRecord {
            page: self.0,
            replay,
            input: input.clone(),
        }]);
        Ok(())
    }
    fn is_open(&self) -> bool {
        !self.1.closed.lock().expect("closed").contains(&self.0)
    }
    fn confirm(&self) -> bool {
        true
    }
    fn finalize(&self, _nonce: u64) -> Result<(), String> {
        Ok(())
    }
    fn into_host_view(self: Box<Self>) -> Option<conn_web::host_runtime::HostView> {
        None
    }
}

/// The outgoing app's handles on the same host.
struct OldCopy(Arc<PagesHost>);

impl OutgoingPages for OldCopy {
    fn take_back(&self) -> bool {
        let mut controller = self.0.controller.lock().expect("controller");
        for owner in controller.values_mut() {
            *owner = "old";
        }
        true
    }
    fn deliver(&self, records: &[QueuedRecord]) -> bool {
        self.0.inner.apply(records);
        true
    }
    fn finalize(&self, _nonce: u64) {
        *self.0.inner.finalized.lock().expect("finalized") += 1;
    }
}

/// Three pages, all the outgoing app's: 1 in the right panel, 2 and 3 in two windows.
fn three_pages(refuses: Option<u64>) -> (Arc<PagesHost>, Go) {
    let host = Arc::new(PagesHost {
        controller: Mutex::new([1, 2, 3].map(|page| (page, "old")).into()),
        refuses,
        ..PagesHost::default()
    });
    let mut go = go_with_pages(&[1, 2, 3]);
    for binding in &mut go.pages[1..] {
        binding.owner = PageOwner::WindowPanel {
            panel: WindowPanelId::random(),
            owner_key: format!("panel-{}", binding.page),
        };
    }
    (host, go)
}

fn session(host: &Arc<PagesHost>) -> SharedSession {
    let session = conn_panel_browser::handover_observer::ObserverSession::open(
        Arc::new(HostPages(Arc::clone(host))),
        REAL_HOST,
        &[PageId(1), PageId(2), PageId(3)],
    )
    .expect("observed");
    Arc::new(Mutex::new(Some(session)))
}

fn controllers(host: &PagesHost) -> [&'static str; 3] {
    let controller = host.controller.lock().expect("controller");
    [1, 2, 3].map(|page| controller[&page])
}

/// Three pages, in the right panel and two windows, and one of them cannot be promoted: DONE is
/// never written, the outgoing app hears it at once, controls all three again, and every key typed
/// meanwhile reaches its page once and in order.
#[test]
fn one_failed_page_cancels_the_whole_handover() {
    // The second one, the main window's own, and the last one.
    for refuses in [2, 1, 3] {
        let (_temp, dir) = channel();
        let (host, go) = three_pages(Some(refuses));
        write_message(&dir, GO, &go).expect("go");
        queue(&dir, 2, 65);
        queue(&dir, 1, 66);
        let observing = session(&host);
        let guest = {
            let (dir, observing) = (dir.clone(), Arc::clone(&observing));
            std::thread::spawn(move || guest_commit(&dir, &mut SessionPages(Some(observing))))
        };
        let started = Instant::now();
        let end = outgoing_after_go(
            &dir,
            me(),
            &|_| true,
            &mut || panic!("nothing to quiesce: DONE was never said"),
            Duration::from_secs(3),
            POLL,
        );
        assert_eq!(guest.join().expect("guest"), CommitStep::Refused);
        assert_eq!(end, OutgoingEnd::Rollback { retire_guest: true });
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "it learns the refusal, and waits for no deadline"
        );
        assert!(read_file(&dir, DONE).is_none(), "DONE is not written");
        assert!(host.inner.applied_seqs().is_empty(), "nothing was replayed");
        let left = observing.lock().expect("session");
        let left = left.as_ref().expect("the session");
        assert!(
            left.promoted_pages().is_empty() && left.observed_pages().is_empty(),
            "the new copy holds none of them"
        );
        // Typed until the outgoing app has its pages back.
        queue(&dir, 3, 67);
        assert!(give_back(&dir, &OldCopy(Arc::clone(&host)), NONCE, POLL));
        assert_eq!(controllers(&host), ["old"; 3], "refused: {refuses}");
        assert_eq!(host.inner.applied_seqs(), [1, 2, 3], "once, in order");
        assert_eq!(*host.inner.finalized.lock().expect("finalized"), 1);
        // A late second try of the same guest gets nothing.
        assert_eq!(
            guest_commit(&dir, &mut SessionPages(Some(session(&host)))),
            CommitStep::Refused
        );
        assert_eq!(controllers(&host), ["old"; 3]);
    }
}

/// A page that closed between READY and GO is gone, not a failure: the others change over.
#[test]
fn a_page_closed_before_go_does_not_cancel_the_handover() {
    let (_temp, dir) = channel();
    let (host, go) = three_pages(None);
    let observing = session(&host);
    host.closed.lock().expect("closed").insert(2);
    write_message(&dir, GO, &go).expect("go");
    queue(&dir, 3, 65);
    let mut pages = SessionPages(Some(observing));
    assert_eq!(guest_commit(&dir, &mut pages), CommitStep::Done);
    assert_eq!(controllers(&host), ["new", "old", "new"]);
    assert_eq!(host.inner.applied_seqs(), [1]);
    assert!(read_outcome(&dir).is_none(), "nobody cancelled");
}

/// The new copy said DONE, and the outgoing app cancelled before the cutover: only one of them
/// controls a page at any time.
#[test]
fn a_lost_cutover_gives_every_page_back() {
    let (_temp, dir) = channel();
    let (host, go) = three_pages(None);
    write_message(&dir, GO, &go).expect("go");
    let observing = session(&host);
    let mut pages = SessionPages(Some(Arc::clone(&observing)));
    assert_eq!(guest_commit(&dir, &mut pages), CommitStep::Done);
    assert_eq!(controllers(&host), ["new"; 3]);
    assert_eq!(
        publish_outcome(&dir, OutcomeKind::Cancel).expect("cancel"),
        Published::Won
    );
    assert_eq!(
        guest_cutover(&dir, &mut pages, &|| false, POLL),
        CutoverResult::Lost
    );
    let left = observing.lock().expect("session");
    let left = left.as_ref().expect("the session");
    assert!(left.promoted_pages().is_empty() && left.observed_pages().is_empty());
    assert!(give_back(&dir, &OldCopy(Arc::clone(&host)), NONCE, POLL));
    assert_eq!(controllers(&host), ["old"; 3]);
}

/// GO came while the new copy had no session yet: with pages to take over it cannot commit.
#[test]
fn a_commit_without_a_connection_to_the_host_is_refused() {
    let (_temp, dir) = channel();
    write_message(&dir, GO, &go_with_pages(&[1])).expect("go");
    for session in [None, Some(Arc::new(Mutex::new(None)))] {
        assert_eq!(
            guest_commit(&dir, &mut SessionPages(session)),
            CommitStep::Refused
        );
        assert!(read_file(&dir, DONE).is_none());
        assert_eq!(
            read_outcome(&dir).map(|outcome| outcome.kind),
            Some(OutcomeKind::Cancel)
        );
        let _ = std::fs::remove_file(dir.join(OUTCOME));
    }
    // Without a live page there is nothing to take over.
    write_message(&dir, GO, &go_with_pages(&[])).expect("go");
    assert_eq!(
        guest_commit(&dir, &mut SessionPages(None)),
        CommitStep::Done
    );
}
