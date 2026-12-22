use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use conn_panel_browser::handover_observer::{PageId, ReplayId};
use conn_panel_browser::handover_queue::{self, Appended, QueuedInput};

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

fn queue(dir: &Path, page: u64, code: u32) -> Appended {
    handover_queue::append(dir, NONCE, PageId(page), key(code)).expect("append")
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
    fn promote(&mut self, pages: &[u64]) {
        self.0
            .promoted
            .lock()
            .expect("promoted")
            .extend_from_slice(pages);
    }
    fn replay(&mut self, records: &[QueuedRecord]) {
        self.0.apply(records);
    }
}

struct Outgoing(Arc<Host>);

impl OutgoingPages for Outgoing {
    fn reclaim(&self) {
        *self.0.reclaimed.lock().expect("reclaimed") += 1;
    }
    fn replay(&self, records: &[QueuedRecord]) {
        self.0.apply(records);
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
    assert_eq!(
        queue(&dir, 1, 67),
        Appended::Closed,
        "the queue refuses appends once taken over"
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
    assert!(rollback(&dir, &Outgoing(Arc::clone(&host)), NONCE, true));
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
        Appended::Queued(ReplayId {
            handover_nonce: NONCE,
            seq: 2
        })
    );
    assert!(rollback(&dir, &Outgoing(Arc::clone(&host)), NONCE, true));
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
