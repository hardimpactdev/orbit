//! [`PanelServiceRuntime`] against a scripted connector, and the pure recovery decisions.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use std::sync::atomic::AtomicUsize;

/// What a fake link saw.
#[derive(Default)]
struct LinkLog {
    sent: Mutex<Vec<ShellToService>>,
    /// Unsplit links let go of (a connection that settled after a quit).
    detached: AtomicUsize,
    shut_down: AtomicUsize,
    /// Split links whose connection was closed.
    disconnected: AtomicUsize,
    /// Split links whose service was waited for after `ShutdownService`.
    waited: AtomicUsize,
}

/// One fake connection: what the service sends, and whether it is closed.
struct FakeWire {
    inbound: Mutex<mpsc::Receiver<ServiceToShell>>,
    /// The fake service's side, for its answer to `ShutdownService`.
    service: mpsc::Sender<ServiceToShell>,
    closed: AtomicBool,
}

struct FakeLink {
    log: Arc<LinkLog>,
    wire: Arc<FakeWire>,
    /// Whether its split fails, as a link whose threads cannot start does.
    split_fails: bool,
}

struct FakeReader(Arc<FakeWire>);

impl LinkReader for FakeReader {
    fn recv(&mut self) -> Result<ServiceToShell, LinkError> {
        let gone = || LinkError::new(LinkErrorKind::Disconnected, "gone");
        let inbound = lock(&self.0.inbound);
        loop {
            if self.0.closed.load(Ordering::Acquire) {
                return Err(gone());
            }
            match inbound.recv_timeout(Duration::from_millis(5)) {
                Ok(message) => return Ok(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(gone()),
            }
        }
    }
}

struct FakeWriter {
    log: Arc<LinkLog>,
    wire: Arc<FakeWire>,
}

impl LinkWriter for FakeWriter {
    fn send(&mut self, command: &ShellToService) -> Result<(), LinkError> {
        if self.wire.closed.load(Ordering::Acquire) {
            return Err(LinkError::new(LinkErrorKind::Disconnected, "closed"));
        }
        lock(&self.log.sent).push(command.clone());
        if *command == ShellToService::ShutdownService {
            let _ = self.wire.service.send(ServiceToShell::ServiceExiting);
        }
        Ok(())
    }
}

struct FakeControl {
    log: Arc<LinkLog>,
    wire: Arc<FakeWire>,
}

impl LinkControl for FakeControl {
    fn disconnect(&self) {
        if !self.wire.closed.swap(true, Ordering::AcqRel) {
            self.log.disconnected.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn wait_exit(&self) {
        self.disconnect();
        self.log.waited.fetch_add(1, Ordering::AcqRel);
    }
}

impl ServiceLink for FakeLink {
    fn service_pid(&self) -> u32 {
        4242
    }

    fn split(self: Box<Self>) -> Result<LinkHalves, LinkError> {
        if self.split_fails {
            return Err(LinkError::new(LinkErrorKind::Other, "no thread"));
        }
        Ok(LinkHalves {
            reader: Box::new(FakeReader(Arc::clone(&self.wire))),
            writer: Box::new(FakeWriter {
                log: Arc::clone(&self.log),
                wire: Arc::clone(&self.wire),
            }),
            control: Box::new(FakeControl {
                log: self.log,
                wire: self.wire,
            }),
        })
    }

    fn detach(self: Box<Self>) {
        self.log.detached.fetch_add(1, Ordering::AcqRel);
    }

    fn shutdown(self: Box<Self>) {
        self.log.shut_down.fetch_add(1, Ordering::AcqRel);
    }
}

/// A connector whose service runs (`existing`) or not, counting each kind of call. Calls wait
/// on `gate` while it is closed, so a test can overlap triggers.
struct FakeConnector {
    existing: AtomicBool,
    spawns: AtomicUsize,
    probes: AtomicUsize,
    gate: Mutex<bool>,
    opened: Condvar,
    log: Arc<LinkLog>,
    inbound: Mutex<Option<mpsc::Sender<ServiceToShell>>>,
    /// Whether a start fails outright.
    spawn_fails: AtomicBool,
    /// Whether the links it makes cannot start their threads.
    split_fails: AtomicBool,
    /// The last link's wire.
    wire: Mutex<Option<Arc<FakeWire>>>,
}

impl FakeConnector {
    fn new(existing: bool) -> Arc<Self> {
        Arc::new(Self {
            existing: AtomicBool::new(existing),
            spawns: AtomicUsize::new(0),
            probes: AtomicUsize::new(0),
            gate: Mutex::new(true),
            opened: Condvar::new(),
            log: Arc::default(),
            inbound: Mutex::new(None),
            spawn_fails: AtomicBool::new(false),
            split_fails: AtomicBool::new(false),
            wire: Mutex::new(None),
        })
    }

    fn close_gate(&self) {
        *lock(&self.gate) = false;
    }

    fn open_gate(&self) {
        *lock(&self.gate) = true;
        self.opened.notify_all();
    }

    fn wait_gate(&self, cancel: &AtomicBool) -> bool {
        let mut open = lock(&self.gate);
        while !*open {
            if cancel.load(Ordering::Acquire) {
                return false;
            }
            open = self
                .opened
                .wait_timeout(open, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn link(&self) -> Box<dyn ServiceLink> {
        let (tx, rx) = mpsc::channel();
        *lock(&self.inbound) = Some(tx.clone());
        let wire = Arc::new(FakeWire {
            inbound: Mutex::new(rx),
            service: tx,
            closed: AtomicBool::new(false),
        });
        *lock(&self.wire) = Some(Arc::clone(&wire));
        Box::new(FakeLink {
            log: Arc::clone(&self.log),
            wire,
            split_fails: self.split_fails.load(Ordering::Acquire),
        })
    }

    fn push(&self, message: ServiceToShell) {
        if let Some(tx) = lock(&self.inbound).as_ref() {
            let _ = tx.send(message);
        }
    }
}

impl Connector for FakeConnector {
    fn connect_or_start(&self, cancel: &AtomicBool) -> Result<Box<dyn ServiceLink>, String> {
        self.spawns.fetch_add(1, Ordering::AcqRel);
        if !self.wait_gate(cancel) {
            return Err("cancelled".into());
        }
        if self.spawn_fails.load(Ordering::Acquire) {
            return Err("the service could not start".into());
        }
        self.existing.store(true, Ordering::Release);
        Ok(self.link())
    }

    fn connect_existing(
        &self,
        cancel: &AtomicBool,
    ) -> Result<Option<Box<dyn ServiceLink>>, String> {
        self.probes.fetch_add(1, Ordering::AcqRel);
        if !self.wait_gate(cancel) {
            return Err("cancelled".into());
        }
        Ok(self.existing.load(Ordering::Acquire).then(|| self.link()))
    }
}

fn runtime_with(connector: &Arc<FakeConnector>) -> &'static PanelServiceRuntime {
    let runtime: &'static PanelServiceRuntime = Box::leak(Box::new(PanelServiceRuntime::new()));
    runtime.set_connector(Arc::clone(connector) as Arc<dyn Connector>);
    runtime
}

fn settle(runtime: &PanelServiceRuntime) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while runtime.is_connecting() {
        assert!(Instant::now() < deadline, "the connection never settled");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn nothing_starts_without_a_bridge_panel_and_quitting_starts_nothing() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    // A launch with no service left running: the recovery look finds none and starts none.
    runtime.try_connect_existing();
    settle(runtime);
    assert!(!runtime.is_running());
    assert_eq!(connector.spawns.load(Ordering::Acquire), 0, "never spawned");
    // Quitting without a bridge panel: no spawn, no shutdown, nothing to detach.
    runtime.shutdown_if_started();
    assert_eq!(connector.spawns.load(Ordering::Acquire), 0);
    assert_eq!(connector.log.shut_down.load(Ordering::Acquire), 0);
    // And nothing starts after the quit.
    runtime.request();
    runtime.try_connect_existing();
    assert!(!runtime.is_connecting() && !runtime.is_running());
    assert_eq!(connector.spawns.load(Ordering::Acquire), 0);
}

/// Every event `runtime` emits from now on.
fn record(runtime: &PanelServiceRuntime) -> Arc<Mutex<Vec<RuntimeEvent>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    runtime.listen(move |event| lock(&sink).push(event.clone()));
    seen
}

/// Everything `seen` recorded, once it is at least `count` events. [`settle`] sees the new state,
/// which the runtime publishes just before it emits the event, so the event may still be on its way.
fn delivered(
    runtime: &PanelServiceRuntime,
    seen: &Mutex<Vec<RuntimeEvent>>,
    count: usize,
) -> Vec<RuntimeEvent> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(seen).len() < count {
        assert!(
            Instant::now() < deadline,
            "event {count} never came: {:?}",
            lock(seen)
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // Whoever emits holds this until it is done, so an event too many is in as well.
    drop(lock(&runtime.events));
    lock(seen).clone()
}

#[test]
fn a_start_or_a_link_that_fails_is_reported_so_whatever_waits_settles() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    let seen = record(runtime);
    // The service cannot start.
    connector.spawn_fails.store(true, Ordering::Release);
    runtime.request();
    settle(runtime);
    assert!(!runtime.is_running());
    let mut expected = vec![RuntimeEvent::ConnectFailed];
    assert_eq!(delivered(runtime, &seen, 1), expected);
    // It starts, but the link's threads cannot: no `Running` is ever published.
    connector.spawn_fails.store(false, Ordering::Release);
    connector.split_fails.store(true, Ordering::Release);
    runtime.request();
    settle(runtime);
    assert!(!runtime.is_running(), "no broken connection is published");
    assert_eq!(runtime.connection(), None);
    assert_eq!(runtime.link_threads(), 0);
    expected.push(RuntimeEvent::ConnectFailed);
    assert_eq!(delivered(runtime, &seen, 2), expected);
    // A recovery look that fails is no failed start: it found nothing.
    runtime.try_connect_existing();
    settle(runtime);
    expected.push(RuntimeEvent::NothingToRecover);
    assert_eq!(delivered(runtime, &seen, 3), expected);
    // A thread that could not start is reported the same way.
    runtime.report_unstarted(&RuntimeEvent::ConnectFailed);
    expected.push(RuntimeEvent::ConnectFailed);
    assert_eq!(delivered(runtime, &seen, 4), expected);
    // And the next start works.
    connector.split_fails.store(false, Ordering::Release);
    runtime.request();
    settle(runtime);
    assert!(runtime.is_running());
    let connection = runtime
        .connection()
        .unwrap_or_else(|| panic!("a connection"));
    expected.push(RuntimeEvent::Connected {
        recovered: false,
        connection,
    });
    assert_eq!(delivered(runtime, &seen, 5), expected);
    runtime.detach_if_started();
}

#[test]
fn messages_carry_a_handle_to_their_own_connection_only() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    let seen = record(runtime);
    runtime.request();
    settle(runtime);
    let first = runtime.connection().unwrap_or_else(|| panic!("connected"));
    connector.push(ServiceToShell::ServiceExiting);
    let deadline = Instant::now() + Duration::from_secs(5);
    let handle = loop {
        let found = lock(&seen).iter().find_map(|event| match event {
            RuntimeEvent::Message(_, handle) => Some(*handle),
            _ => None,
        });
        if let Some(handle) = found {
            break handle;
        }
        assert!(Instant::now() < deadline, "no message");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(handle.connection(), first, "bound when it was read");
    let reply = ShellToService::ForwardReply {
        forward_id: conn_panel_service_proto::ForwardedRequestId(1),
        outcome: conn_panel_service_proto::ForwardOutcome::NoConnection,
    };
    assert!(runtime.send_on(first, reply.clone()).is_ok(), "live: sent");
    // The connection ends; a new one takes its place.
    if let Some(wire) = lock(&connector.wire).as_ref() {
        wire.closed.store(true, Ordering::Release);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while !lock(&seen).contains(&RuntimeEvent::Lost) {
        assert!(Instant::now() < deadline, "never lost");
        std::thread::sleep(Duration::from_millis(5));
    }
    runtime.request();
    settle(runtime);
    let second = runtime
        .connection()
        .unwrap_or_else(|| panic!("reconnected"));
    assert_ne!(second, first, "a new connection, a new id");
    let before = lock(&connector.log.sent).len();
    assert!(
        runtime.send_on(first, reply).is_err(),
        "an answer bound to the ended connection is dropped"
    );
    assert!(
        runtime
            .send_on(
                second,
                ShellToService::RevokeNodes {
                    session_id: BridgeSessionId(1),
                    reason: "now".into(),
                },
            )
            .is_ok()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&connector.log.sent).len() == before {
        assert!(Instant::now() < deadline, "never written");
        std::thread::sleep(Duration::from_millis(5));
    }
    let after: Vec<ShellToService> = lock(&connector.log.sent)[before..].to_vec();
    assert!(
        !after
            .iter()
            .any(|command| matches!(command, ShellToService::ForwardReply { .. })),
        "the replacement never sees the stale answer: {after:?}"
    );
    runtime.detach_if_started();
}

#[test]
fn a_bridge_panel_starts_the_service_once() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    runtime.request();
    runtime.request();
    settle(runtime);
    runtime.request();
    assert!(runtime.is_running());
    assert_eq!(connector.spawns.load(Ordering::Acquire), 1, "one start");
    assert_eq!(runtime.service_pid(), Some(4242));
    assert_eq!(runtime.recovery_generation(), 0, "a start is no recovery");
}

#[test]
fn a_hold_blocks_every_connection_until_released() {
    let connector = FakeConnector::new(true);
    let runtime = runtime_with(&connector);
    runtime.hold();
    runtime.request();
    runtime.try_connect_existing();
    assert!(!runtime.is_connecting() && !runtime.is_running());
    assert_eq!(
        connector.spawns.load(Ordering::Acquire),
        0,
        "no supersession"
    );
    assert_eq!(
        connector.probes.load(Ordering::Acquire),
        0,
        "not even a probe"
    );
    // A cancelled or refused handover quits while held: the outgoing service is never touched.
    runtime.shutdown_if_started();
    runtime.release_hold();
    assert_eq!(connector.spawns.load(Ordering::Acquire), 0);
    assert_eq!(connector.probes.load(Ordering::Acquire), 0);
    assert_eq!(connector.log.shut_down.load(Ordering::Acquire), 0);
}

#[test]
fn release_and_prepare_after_launch_coalesce_into_one_recovery_generation() {
    let connector = FakeConnector::new(true);
    let runtime = runtime_with(&connector);
    runtime.hold();
    connector.close_gate();
    // The handover's release and the launch's recovery look overlap.
    runtime.release_hold();
    runtime.try_connect_existing();
    runtime.try_connect_existing();
    connector.open_gate();
    settle(runtime);
    runtime.try_connect_existing();
    assert!(runtime.is_running());
    assert_eq!(connector.probes.load(Ordering::Acquire), 1, "one pass");
    assert_eq!(runtime.recovery_attempts(), 1);
    assert_eq!(
        runtime.recovery_generation(),
        1,
        "one generation for every panel"
    );
    assert_eq!(
        connector.spawns.load(Ordering::Acquire),
        0,
        "recovery never spawns"
    );
}

#[test]
fn a_panel_asking_during_a_fruitless_recovery_look_starts_the_service_after_it() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    connector.close_gate();
    runtime.try_connect_existing();
    runtime.request();
    connector.open_gate();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !runtime.is_running() {
        assert!(Instant::now() < deadline, "never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(connector.spawns.load(Ordering::Acquire), 1);
    assert_eq!(runtime.recovery_generation(), 0, "nothing was recovered");
}

#[test]
fn detach_and_shutdown_follow_the_quit_mode() {
    for (mode, waited) in [(ServiceQuit::Detach, 0), (ServiceQuit::Shutdown, 1)] {
        let connector = FakeConnector::new(false);
        let runtime = runtime_with(&connector);
        runtime.request();
        settle(runtime);
        assert!(runtime.is_running());
        match mode {
            ServiceQuit::Detach => runtime.detach_if_started(),
            ServiceQuit::Shutdown => runtime.shutdown_if_started(),
        }
        // Idempotent, and the other mode no longer applies.
        runtime.shutdown_if_started();
        runtime.detach_if_started();
        assert_eq!(runtime.quit_mode(), Some(mode));
        // A detach closes the connection and asks nothing; a shutdown asks the service to stop,
        // gets its answer, then waits for it.
        assert_eq!(connector.log.disconnected.load(Ordering::Acquire), 1);
        assert_eq!(connector.log.waited.load(Ordering::Acquire), waited);
        assert_eq!(
            lock(&connector.log.sent).contains(&ShellToService::ShutdownService),
            mode == ServiceQuit::Shutdown
        );
        assert!(!runtime.is_running());
    }
}

#[test]
fn a_quit_during_a_connection_cancels_it() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    connector.close_gate();
    runtime.request();
    runtime.detach_if_started();
    assert!(!runtime.is_running());
    assert_eq!(
        connector.log.detached.load(Ordering::Acquire),
        0,
        "nothing reached"
    );
}

#[test]
fn messages_flow_both_ways_through_the_link_thread() {
    let connector = FakeConnector::new(false);
    let runtime = runtime_with(&connector);
    let events = runtime.subscribe();
    assert!(
        runtime.send(ShellToService::ShutdownService).is_err(),
        "not yet"
    );
    runtime.request();
    settle(runtime);
    runtime
        .send(ShellToService::RevokeNodes {
            session_id: BridgeSessionId(3),
            reason: "Panel closed".into(),
        })
        .expect("send");
    connector.push(ServiceToShell::ServiceExiting);
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)),
        Ok(ServiceToShell::ServiceExiting)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock(&connector.log.sent).is_empty() {
        assert!(Instant::now() < deadline, "never sent");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(matches!(
        lock(&connector.log.sent).first(),
        Some(ShellToService::RevokeNodes { .. })
    ));
}

fn recorded(owner: &str, fingerprint: &str) -> SessionConfig {
    let mut config: SessionConfig =
        serde_json::from_value(serde_json::json!({"panel_id": "p", "is_remote": false}))
            .unwrap_or_else(|err| panic!("config: {err}"));
    config.owner_panel_key = Some(owner.into());
    config.host_compat_fingerprint = Some(fingerprint.into());
    config.cef_page_id = Some(1);
    config.cef_document_id = Some(7);
    config.cef_nav_seq = Some(3);
    config.cef_host_incarnation = Some(CefHostIncarnation {
        pid: 9,
        start_time_us: 100,
    });
    config
}

#[test]
fn recovery_reattaches_only_owned_matching_sessions_and_closes_the_rest() {
    let sessions = vec![
        (BridgeSessionId(1), recorded("tab:a", "f-a")),
        (BridgeSessionId(2), recorded("tab:b", "old")),
        (BridgeSessionId(3), recorded("tab:gone", "f-g")),
        (BridgeSessionId(4), recorded("tab:a", "f-a")),
    ];
    let panels = vec![
        // A foreground panel and a parked one.
        RecoverablePanel {
            owner_panel_key: "tab:a".into(),
            fingerprint: "f-a".into(),
        },
        RecoverablePanel {
            owner_panel_key: "tab:b".into(),
            fingerprint: "f-b".into(),
        },
        // A panel without a session gets nothing here: recovery never starts a session.
        RecoverablePanel {
            owner_panel_key: "tab:new".into(),
            fingerprint: "f-n".into(),
        },
    ];
    assert_eq!(
        plan_recovery(&sessions, &panels),
        vec![
            RecoveryAction::Reattach {
                session_id: BridgeSessionId(1),
                owner_panel_key: "tab:a".into(),
            },
            RecoveryAction::Close {
                session_id: BridgeSessionId(2),
                reason: "the panel's host changed",
            },
            RecoveryAction::Close {
                session_id: BridgeSessionId(3),
                reason: "no open panel owns it",
            },
            RecoveryAction::Close {
                session_id: BridgeSessionId(4),
                reason: "another session holds the panel",
            },
        ]
    );
}

#[test]
fn an_unchanged_document_keeps_its_grants_and_a_detached_navigation_or_failure_revokes() {
    let config = recorded("tab:a", "f");
    let incarnation = config.cef_host_incarnation;
    let live = |document, nav_seq| Some(LivePage { document, nav_seq });
    assert_eq!(
        page_continuity(&config, incarnation, live(Some(7), 3)),
        PageContinuity::Unchanged
    );
    // A navigation, or a detached LoadFailed (same document, a higher nav_seq).
    assert_eq!(
        page_continuity(&config, incarnation, live(Some(8), 4)),
        PageContinuity::Navigated
    );
    assert_eq!(
        page_continuity(&config, incarnation, live(Some(7), 4)),
        PageContinuity::Navigated
    );
    // Another host process, even with the same page id, or no page: replace the view.
    let other = Some(CefHostIncarnation {
        pid: 9,
        start_time_us: 101,
    });
    assert_eq!(
        page_continuity(&config, other, live(Some(7), 3)),
        PageContinuity::Replace
    );
    assert_eq!(
        page_continuity(&config, incarnation, None),
        PageContinuity::Replace
    );
}

fn addon(external: Option<&str>, capabilities: &[&str]) -> crate::addons::PanelAddon {
    let mut manifest: crate::addons::PanelAddonManifest =
        serde_json::from_value(serde_json::json!({"id": "orbit", "name": "Orbit"}))
            .unwrap_or_else(|err| panic!("manifest: {err}"));
    manifest.url = external.map(str::to_owned);
    manifest.capabilities = capabilities.iter().map(|c| (*c).to_owned()).collect();
    crate::addons::PanelAddon {
        manifest,
        root_dir: external.is_none().then(|| PathBuf::from("/panels/orbit")),
        entry_rel_path: external.is_none().then(|| "dist/index.html".to_owned()),
        // A local manifest: a static one holds its switch at the bridge's own origin.
        synced: external.is_some(),
        bundled: false,
        placeholder: None,
    }
}

#[test]
fn the_fingerprint_covers_every_same_host_axis_and_the_bridge_origin() {
    let base = addon(None, &["api.send"]);
    let origin = Some("http://127.0.0.1:4000");
    let fingerprint = HostCompatInputs::for_addon(&base, origin).fingerprint();
    assert_eq!(fingerprint.len(), 64);
    assert_eq!(
        fingerprint,
        HostCompatInputs::for_addon(&base, origin).fingerprint(),
        "stable"
    );
    let differs = |changed: &crate::addons::PanelAddon, origin: Option<&str>| {
        HostCompatInputs::for_addon(changed, origin).fingerprint() != fingerprint
    };
    assert!(
        differs(&base, Some("http://127.0.0.1:4001")),
        "bridge origin"
    );
    assert!(differs(&addon(None, &[]), origin), "api.send");
    let mut changed = base.clone();
    changed.bundled = true;
    assert!(differs(&changed, origin), "bundled");
    let mut changed = base.clone();
    changed.synced = true;
    assert!(differs(&changed, origin), "synced");
    let mut changed = base.clone();
    changed.placeholder = Some(crate::addons::PanelPlaceholder::ProfilePending);
    assert!(differs(&changed, origin), "placeholder");
    let mut changed = base.clone();
    changed.manifest.settings = Some(serde_json::Map::new());
    assert!(differs(&changed, origin), "settings");
    let mut changed = base.clone();
    changed.root_dir = Some(PathBuf::from("/panels/other"));
    assert!(differs(&changed, origin), "static root");
    let mut changed = base.clone();
    changed.entry_rel_path = Some("index.html".into());
    assert!(differs(&changed, origin), "entry");
    let mut changed = base;
    changed.manifest.id = "orbit-2".into();
    assert!(differs(&changed, origin), "registration");
    let remote = addon(Some("https://fleet.example.test/"), &["api.send"]);
    let remote_fingerprint = HostCompatInputs::for_addon(&remote, origin).fingerprint();
    let mut routed = remote;
    routed.manifest.orbit_route = Some(crate::addons::OrbitRoute {
        project_id: 1,
        instance_id: 2,
    });
    assert_ne!(
        HostCompatInputs::for_addon(&routed, origin).fingerprint(),
        remote_fingerprint,
        "nodes route"
    );
    let moved = addon(Some("https://fleet2.example.test/"), &["api.send"]);
    assert_ne!(
        HostCompatInputs::for_addon(&moved, origin).fingerprint(),
        remote_fingerprint,
        "registered origin"
    );
}

#[test]
fn the_ledger_round_trips_privately_and_an_unreadable_one_is_empty() {
    let dir = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let path = dir.path().join("panel-sessions.json");
    assert_eq!(SessionLedger::load(&path), SessionLedger::default());
    let mut ledger = SessionLedger::default();
    ledger.sessions.insert("tab:a".into(), BridgeSessionId(5));
    ledger
        .save(&path)
        .unwrap_or_else(|err| panic!("save: {err}"));
    assert_eq!(SessionLedger::load(&path), ledger);
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(&path)
        .unwrap_or_else(|err| panic!("meta: {err}"))
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    std::fs::write(&path, b"not json").unwrap_or_else(|err| panic!("write: {err}"));
    assert_eq!(SessionLedger::load(&path), SessionLedger::default());
}

#[test]
fn development_services_live_per_executable_and_profile_and_release_needs_the_bundle() {
    let dir = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let exe = dir.path().join("conn-app");
    std::fs::write(&exe, b"app").unwrap_or_else(|err| panic!("write: {err}"));
    let none = |_: &str| None;
    assert_eq!(
        service_executable(&exe, AppChannel::Dev, &none),
        Ok(None),
        "no service beside it"
    );
    let beside = dir.path().join("conn-panel-service");
    std::fs::write(&beside, b"svc").unwrap_or_else(|err| panic!("write: {err}"));
    assert_eq!(
        service_executable(&exe, AppChannel::Dev, &none),
        Ok(Some(beside.clone()))
    );
    let explicit = dir.path().join("other-service");
    std::fs::write(&explicit, b"svc").unwrap_or_else(|err| panic!("write: {err}"));
    let named = explicit.clone().into_os_string();
    let env = move |name: &str| (name == "CONN_PANEL_SERVICE_BIN").then(|| named.clone());
    assert_eq!(
        service_executable(&exe, AppChannel::Dev, &env),
        Ok(Some(explicit))
    );
    // An unbundled executable is no official bundle: a release build starts nothing.
    assert_eq!(
        service_executable(&exe, AppChannel::Release, &env),
        Ok(None)
    );
    let profile_a = dir.path().join("profile-a");
    let profile_b = dir.path().join("profile-b");
    let a = dev_socket_dir(&beside, &profile_a, 501).unwrap_or_else(|err| panic!("{err}"));
    assert_eq!(
        a,
        dev_socket_dir(&beside, &profile_a, 501).unwrap_or_else(|err| panic!("{err}")),
        "stable"
    );
    assert_ne!(
        a,
        dev_socket_dir(&beside, &profile_b, 501).unwrap_or_else(|err| panic!("{err}")),
        "per profile"
    );
    assert!(a.to_string_lossy().starts_with("/tmp/cps-501-"));
}

/// [`PanelServiceRuntime`] over a real local Unix socket: an [`IpcServer`] stands in for the
/// service and speaks the chunked codec, so frames arrive as late and as fragmented as a real
/// socket delivers them. The runtime is isolated ([`PanelServiceRuntime::new`]); the process
/// runtime stays untouched ([`disabled`]).
#[cfg(target_os = "macos")]
mod socket {
    use super::*;
    use conn_panel_service::client::{ClientControl, ClientReader, ClientWriter};
    use conn_panel_service_proto::{Chunker, Reassembler};
    use conn_web::ipc::{self, Connection, IpcServer, PeerRequirement};

    const WAIT: Duration = Duration::from_secs(10);

    fn pass<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> T {
        result.unwrap_or_else(|err| panic!("{what}: {err}"))
    }

    /// A link over the shell's end of a real connection.
    struct SocketLink(Connection);

    impl ServiceLink for SocketLink {
        fn service_pid(&self) -> u32 {
            std::process::id()
        }

        fn split(self: Box<Self>) -> Result<LinkHalves, LinkError> {
            let fail = |err: ipc::IpcError| LinkError::new(LinkErrorKind::Other, err.to_string());
            let writer = self.0.try_clone().map_err(fail)?;
            let shutdown = self.0.shutdown_handle().map_err(fail)?;
            let pid = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
            Ok(LinkHalves {
                reader: Box::new(ClientReader::new(self.0)),
                writer: Box::new(ClientWriter::new(writer)),
                control: Box::new(ClientControl::new(shutdown, pid, Duration::ZERO)),
            })
        }

        fn detach(self: Box<Self>) {
            self.0.shutdown();
        }

        fn shutdown(self: Box<Self>) {
            self.0.shutdown();
        }
    }

    /// Each `connect_or_start` makes a fresh connection and hands its service end to the test.
    struct SocketConnector {
        _root: tempfile::TempDir,
        dir: PathBuf,
        server: IpcServer,
        services: Mutex<mpsc::Sender<Connection>>,
    }

    impl SocketConnector {
        fn new() -> (Arc<Self>, mpsc::Receiver<Connection>) {
            let root = pass(
                tempfile::Builder::new().prefix("cpsb").tempdir_in("/tmp"),
                "tempdir",
            );
            let dir = root.path().join("ns");
            let server = pass(IpcServer::bind(&dir, PeerRequirement::SameUser), "bind");
            let (tx, rx) = mpsc::channel();
            let connector = Arc::new(Self {
                _root: root,
                dir,
                server,
                services: Mutex::new(tx),
            });
            (connector, rx)
        }
    }

    impl Connector for SocketConnector {
        fn connect_or_start(&self, _cancel: &AtomicBool) -> Result<Box<dyn ServiceLink>, String> {
            let (shell, service) = std::thread::scope(|scope| {
                let accepted = scope.spawn(|| self.server.accept_raw());
                let shell = ipc::connect(&self.dir, &PeerRequirement::SameUser);
                let service = accepted.join().map_err(|_| "accept panicked".to_owned());
                (shell, service)
            });
            let shell = shell.map_err(|err| err.to_string())?;
            let service = service?.map_err(|err| err.to_string())?;
            lock(&self.services)
                .send(service)
                .map_err(|err| err.to_string())?;
            Ok(Box::new(SocketLink(shell)))
        }

        fn connect_existing(
            &self,
            _cancel: &AtomicBool,
        ) -> Result<Option<Box<dyn ServiceLink>>, String> {
            Ok(None)
        }
    }

    /// The service's end: writes chunked `ServiceToShell`, reads chunked `ShellToService`.
    struct Service {
        connection: Connection,
        chunker: Chunker,
        reassembler: Reassembler,
    }

    impl Service {
        fn new(connection: Connection) -> Self {
            Self {
                connection,
                chunker: Chunker::new(),
                reassembler: Reassembler::new(),
            }
        }

        fn reader(&self) -> Self {
            Self::new(pass(self.connection.try_clone(), "clone"))
        }

        /// Writes `message`, each frame whole.
        fn send(&mut self, message: &ServiceToShell) -> Result<(), ipc::IpcError> {
            for frame in pass(self.chunker.encode(message, &[]), "encode") {
                self.connection.send_raw_frame_until(&frame, None)?;
            }
            Ok(())
        }

        /// Writes `message` a few bytes at a time, pausing far longer than any poll slice
        /// between pieces, the header split too.
        fn send_fragmented(&mut self, message: &ServiceToShell) {
            for frame in pass(self.chunker.encode(message, &[]), "encode") {
                let len = pass(u32::try_from(frame.len()), "length");
                let mut bytes = len.to_le_bytes().to_vec();
                bytes.extend([0, 0, 0, 0]);
                bytes.extend(&frame);
                let mut pieces = vec![bytes.split_off(3)];
                pieces.insert(0, bytes);
                let rest = pieces.pop().unwrap_or_default();
                for piece in rest.chunks(8 * 1024) {
                    pieces.push(piece.to_vec());
                }
                for piece in pieces {
                    pass(
                        ipc::send_raw_for_tests(&self.connection, &piece, &[]),
                        "piece",
                    );
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
        }

        /// The next command, or `None` at the end of the stream.
        fn recv(&mut self) -> Option<ShellToService> {
            loop {
                let limit = ipc::ReadLimit::new(Instant::now() + WAIT, None);
                let frame = self.connection.recv_raw_frame_limited(limit).ok()?;
                if let Some(message) = pass(self.reassembler.push(&frame), "reassemble") {
                    return Some(pass(message.decode(), "decode"));
                }
            }
        }
    }

    /// Every event of a runtime, in order.
    #[derive(Default)]
    struct Events {
        seen: Mutex<Vec<RuntimeEvent>>,
        changed: Condvar,
    }

    impl Events {
        fn attach(runtime: &PanelServiceRuntime) -> Arc<Self> {
            let events = Arc::new(Self::default());
            let sink = Arc::clone(&events);
            runtime.listen(move |event| {
                lock(&sink.seen).push(event.clone());
                sink.changed.notify_all();
            });
            events
        }

        fn wait_until(&self, what: &str, done: impl Fn(&[RuntimeEvent]) -> bool) {
            let deadline = Instant::now() + WAIT;
            let mut seen = lock(&self.seen);
            while !done(&seen) {
                let left = deadline.saturating_duration_since(Instant::now());
                assert!(!left.is_zero(), "never {what}: {seen:?}");
                seen = self
                    .changed
                    .wait_timeout(seen, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
        }

        fn snapshot(&self) -> Vec<RuntimeEvent> {
            lock(&self.seen).clone()
        }
    }

    fn count(events: &[RuntimeEvent], wanted: &RuntimeEvent) -> usize {
        events.iter().filter(|event| *event == wanted).count()
    }

    fn connected(events: &[RuntimeEvent]) -> usize {
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    RuntimeEvent::Connected {
                        recovered: false,
                        ..
                    }
                )
            })
            .count()
    }

    /// `events` with every connection id as 0, after checking that each message is bound to
    /// the connection whose `Connected` preceded it.
    fn strip(events: Vec<RuntimeEvent>) -> Vec<RuntimeEvent> {
        let mut live = None;
        events
            .into_iter()
            .map(|event| match event {
                RuntimeEvent::Connected {
                    recovered,
                    connection,
                } => {
                    assert_ne!(live, Some(connection), "each connection is new");
                    live = Some(connection);
                    up(recovered)
                }
                RuntimeEvent::Message(message, handle) => {
                    assert_eq!(
                        Some(handle.connection()),
                        live,
                        "bound to the connection it came on"
                    );
                    msg(message)
                }
                other => other,
            })
            .collect()
    }

    fn up(recovered: bool) -> RuntimeEvent {
        RuntimeEvent::Connected {
            recovered,
            connection: ConnectionId(0),
        }
    }

    fn msg(message: ServiceToShell) -> RuntimeEvent {
        RuntimeEvent::Message(message, ReplyHandle::on(ConnectionId(0)))
    }

    fn error(message: String) -> ServiceToShell {
        ServiceToShell::Error {
            request_id: None,
            code: None,
            message,
        }
    }

    fn revoke(index: u64, reason: String) -> ShellToService {
        ShellToService::RevokeNodes {
            session_id: BridgeSessionId(index),
            reason,
        }
    }

    fn wait_threads(runtime: &PanelServiceRuntime, what: &str) {
        let deadline = Instant::now() + WAIT;
        while runtime.link_threads() != 0 {
            assert!(
                Instant::now() < deadline,
                "{what}: link threads left behind"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn isolated() -> (
        &'static PanelServiceRuntime,
        mpsc::Receiver<Connection>,
        Arc<Events>,
    ) {
        assert!(disabled(), "tests never reach the process's panel service");
        let (connector, services) = SocketConnector::new();
        let runtime: &'static PanelServiceRuntime = Box::leak(Box::new(PanelServiceRuntime::new()));
        runtime.set_connector(connector);
        let events = Events::attach(runtime);
        (runtime, services, events)
    }

    #[test]
    fn fragmented_frames_and_traffic_both_ways_flow_until_a_clean_shutdown() {
        let (runtime, services, events) = isolated();
        runtime.request();
        let mut service = Service::new(pass(services.recv_timeout(WAIT), "connection"));
        events.wait_until("connected", |seen| connected(seen) == 1);
        assert_eq!(runtime.link_threads(), 2, "a reader and a writer");

        // The shell writes while the service writes.
        let mut inbound = service.reader();
        let commands = 200u64;
        let reading = std::thread::spawn(move || {
            let received = (0..commands)
                .map(|_| inbound.recv().unwrap_or_else(|| panic!("ended early")))
                .collect::<Vec<_>>();
            (received, inbound)
        });
        let writing = std::thread::spawn(move || {
            for index in 0..commands {
                pass(
                    runtime.send(revoke(index, "r".repeat(10_000))),
                    "queue a command",
                );
            }
        });
        let fragmented = error("f".repeat(64 * 1024));
        let chunked = error("c".repeat(5 * 1024 * 1024));
        let small = error("s".into());
        service.send_fragmented(&fragmented);
        pass(service.send(&chunked), "a chunked message");
        service.send_fragmented(&small);
        pass(writing.join().map_err(|_| "panicked"), "writer");
        let (received, mut answering) = pass(reading.join().map_err(|_| "panicked"), "reader");
        assert_eq!(received.len(), 200);
        for (index, command) in (0..commands).zip(&received) {
            assert_eq!(*command, revoke(index, "r".repeat(10_000)), "in order");
        }
        events.wait_until("all three messages", |seen| seen.len() == 4);
        assert_eq!(
            strip(events.snapshot()),
            vec![up(false), msg(fragmented), msg(chunked), msg(small)],
            "whole messages, in order, and the slow frames never cost the connection"
        );

        // The service answers `ShutdownService` and leaves.
        let answered = std::thread::spawn(move || {
            while let Some(command) = answering.recv() {
                if command == ShellToService::ShutdownService {
                    pass(service.send(&ServiceToShell::ServiceExiting), "answer");
                    service.connection.shutdown();
                    return true;
                }
            }
            false
        });
        let started = Instant::now();
        runtime.shutdown_if_started();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no wait past the answer"
        );
        assert!(
            pass(answered.join().map_err(|_| "panicked"), "service"),
            "the service was asked to stop"
        );
        wait_threads(runtime, "after the shutdown");
        let seen = events.snapshot();
        assert_eq!(
            count(&seen, &RuntimeEvent::Lost),
            0,
            "a quit is no loss: {seen:?}"
        );
        assert!(!strip(seen).contains(&msg(ServiceToShell::ServiceExiting)));
    }

    #[test]
    fn a_lost_connection_is_reported_once_before_its_replacement_connects() {
        let (runtime, services, events) = isolated();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let hooked = Arc::clone(&reports);
        runtime.set_lost_hook(Some(Arc::new(move |report: &LostReport| {
            lock(&hooked).push(*report);
        })));
        // The replacement is asked for from inside the `Lost` emit.
        runtime.listen(move |event| {
            if *event == RuntimeEvent::Lost {
                runtime.request();
            }
        });
        runtime.request();
        let mut first = Service::new(pass(services.recv_timeout(WAIT), "first"));
        // An unsolicited `ServiceExiting` reaches the app while nothing quits.
        pass(first.send(&error("before".into())), "message");
        pass(first.send(&ServiceToShell::ServiceExiting), "exiting");
        first.connection.shutdown();
        let second = Service::new(pass(services.recv_timeout(WAIT), "second"));
        events.wait_until("reconnected", |seen| connected(seen) == 2);
        assert_eq!(
            strip(events.snapshot()),
            vec![
                up(false),
                msg(error("before".into())),
                msg(ServiceToShell::ServiceExiting),
                RuntimeEvent::Lost,
                up(false),
            ]
        );
        assert_eq!(
            lock(&reports).as_slice(),
            [LostReport {
                pid: std::process::id(),
                side: LostSide::ReaderEnded,
                kind: LinkErrorKind::Disconnected,
            }]
        );
        assert_eq!(runtime.link_threads(), 2, "only the replacement's threads");
        let started = Instant::now();
        runtime.detach_if_started();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "a detach never waits"
        );
        let mut second = second;
        assert_eq!(second.recv(), None, "the service sees the shell go");
        wait_threads(runtime, "after the detach");
        assert_eq!(count(&events.snapshot(), &RuntimeEvent::Lost), 1);
    }

    #[test]
    fn a_writer_that_cannot_write_loses_once_and_nothing_follows_the_loss() {
        let (runtime, services, events) = isolated();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let hooked = Arc::clone(&reports);
        runtime.set_lost_hook(Some(Arc::new(move |report: &LostReport| {
            lock(&hooked).push(*report);
        })));
        runtime.request();
        let service = Service::new(pass(services.recv_timeout(WAIT), "connection"));
        events.wait_until("connected", |seen| connected(seen) == 1);
        // The service keeps talking but never reads.
        let mut talking = service.reader();
        let chatter = std::thread::spawn(move || {
            let mut sent = 0usize;
            while talking.send(&error(format!("tick {sent}"))).is_ok() {
                sent += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            sent
        });
        // A command far larger than both socket buffers can never be written in time.
        pass(
            runtime.send(revoke(1, "x".repeat(3 * 1024 * 1024))),
            "queue",
        );
        events.wait_until("lost", |seen| seen.contains(&RuntimeEvent::Lost));
        assert!(
            runtime.send(revoke(2, "late".into())).is_err(),
            "the queue is gone"
        );
        wait_threads(runtime, "after the writer failed");
        let ticks = pass(chatter.join().map_err(|_| "panicked"), "chatter");
        assert!(ticks > 0, "the service talked");
        let seen = events.snapshot();
        let lost_at = seen
            .iter()
            .position(|event| *event == RuntimeEvent::Lost)
            .unwrap_or(usize::MAX);
        assert_eq!(lost_at, seen.len() - 1, "nothing after the loss: {seen:?}");
        assert_eq!(count(&seen, &RuntimeEvent::Lost), 1);
        let reports = lock(&reports).clone();
        assert_eq!(reports.len(), 1, "{reports:?}");
        assert_eq!(reports[0].side, LostSide::WriterFailed);
        drop(service);
    }

    #[test]
    fn a_detach_or_a_shutdown_never_waits_on_a_blocked_writer() {
        for mode in [ServiceQuit::Detach, ServiceQuit::Shutdown] {
            let (runtime, services, events) = isolated();
            runtime.request();
            // The service never reads and never answers.
            let service = Service::new(pass(services.recv_timeout(WAIT), "connection"));
            events.wait_until("connected", |seen| connected(seen) == 1);
            pass(
                runtime.send(revoke(1, "x".repeat(3 * 1024 * 1024))),
                "queue",
            );
            std::thread::sleep(Duration::from_millis(100));
            let started = Instant::now();
            match mode {
                ServiceQuit::Detach => runtime.detach_if_started(),
                ServiceQuit::Shutdown => runtime.shutdown_if_started(),
            }
            let took = started.elapsed();
            let bound = match mode {
                ServiceQuit::Detach => Duration::from_secs(1),
                // At most the write timeout, then the answer's wait ends with the stream.
                ServiceQuit::Shutdown => SHUTDOWN_ACK + Duration::from_secs(1),
            };
            assert!(took < bound, "{mode:?} took {took:?}");
            wait_threads(runtime, "after the quit");
            assert_eq!(
                count(&events.snapshot(), &RuntimeEvent::Lost),
                0,
                "{mode:?}"
            );
            drop(service);
        }
    }
}
