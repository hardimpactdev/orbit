//! [`PanelServiceRuntime`] against a scripted connector, and the pure recovery decisions.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use std::sync::atomic::AtomicUsize;

/// What a fake link saw.
#[derive(Default)]
struct LinkLog {
    sent: Mutex<Vec<ShellToService>>,
    detached: AtomicUsize,
    shut_down: AtomicUsize,
}

struct FakeLink {
    log: Arc<LinkLog>,
    inbound: mpsc::Receiver<ServiceToShell>,
}

impl ServiceLink for FakeLink {
    fn send(&mut self, command: &ShellToService) -> Result<(), String> {
        lock(&self.log.sent).push(command.clone());
        Ok(())
    }

    fn recv(&mut self, wait: Duration) -> Result<ServiceToShell, LinkError> {
        match self.inbound.recv_timeout(wait) {
            Ok(message) => Ok(message),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(LinkError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(LinkError::Closed("gone".into())),
        }
    }

    fn service_pid(&self) -> u32 {
        4242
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
        *lock(&self.inbound) = Some(tx);
        Box::new(FakeLink {
            log: Arc::clone(&self.log),
            inbound: rx,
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
    for (mode, detached, shut_down) in [(ServiceQuit::Detach, 1, 0), (ServiceQuit::Shutdown, 0, 1)]
    {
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
        assert_eq!(connector.log.detached.load(Ordering::Acquire), detached);
        assert_eq!(connector.log.shut_down.load(Ordering::Acquire), shut_down);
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
        HostCompatInputs::for_addon(&base.clone(), origin).fingerprint(),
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
    let mut changed = base.clone();
    changed.manifest.id = "orbit-2".into();
    assert!(differs(&changed, origin), "registration");
    let remote = addon(Some("https://fleet.example.test/"), &["api.send"]);
    let remote_fingerprint = HostCompatInputs::for_addon(&remote, origin).fingerprint();
    let mut routed = remote.clone();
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
