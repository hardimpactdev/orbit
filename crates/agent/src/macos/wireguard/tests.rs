//! Manager tests on a mock host, and a real encrypted WireGuard exchange between two engines over loopback UDP.
//! None of them needs root or touches the Mac's network.

use std::collections::VecDeque;
use std::net::Ipv6Addr;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Condvar;
use std::time::Duration;

use boringtun::noise::{Packet, Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use futures::FutureExt as _;
use libc::qos_class_t::{self, QOS_CLASS_UNSPECIFIED, QOS_CLASS_USER_INTERACTIVE};
use tokio::sync::mpsc;

use super::config::tests::{KEY_A, KEY_B, KEY_C, safe};
use super::sysnet::tests::MockSysNet;
use super::utun::ChannelTun;
use super::*;

/// The test ends of the channel devices the mock opener hands out, kept so the engines keep running.
pub(crate) type Ends = Arc<Mutex<Vec<(mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>)>>>;

/// Binds an engine's UDP socket to 127.0.0.1 alone, as a dual-stack socket like [`bind_udp`]'s where the host has IPv6.
///
/// macOS can give a wildcard socket an ephemeral port that a parallel test already holds on 127.0.0.1. It then delivers
/// what the peer sends to that more specific socket, and the handshake never completes. Only one socket can hold this
/// exact address and port.
pub(super) fn bind_loopback(port: Option<u16>) -> Result<std::net::UdpSocket, String> {
    let port = port.unwrap_or(0);
    let loopback = std::net::Ipv4Addr::LOCALHOST;
    let socket = std::net::UdpSocket::bind((loopback.to_ipv6_mapped(), port))
        .or_else(|_| std::net::UdpSocket::bind((loopback, port)))
        .map_err(|e| format!("bind loopback UDP port {port}: {e}"))?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(socket)
}

/// The binds a test still expects, in order: a port, or `None` for an open one.
pub(super) type ExpectedBinds = Arc<Mutex<VecDeque<Option<u16>>>>;

/// A binder that takes exactly the `expected` binds, in order, and fails the test on any other. It serves the port of
/// `held` from `held` itself, so no parallel test can take that port before the engine asks for it. An open bind gets
/// another port, as on a Mac. A test ends by checking that no expected bind is left.
pub(super) fn bind_as_expected(
    held: std::net::UdpSocket,
    expected: impl Into<VecDeque<Option<u16>>>,
) -> (Arc<SocketBinder>, ExpectedBinds) {
    let left: ExpectedBinds = Arc::new(Mutex::new(expected.into()));
    let binds = Arc::clone(&left);
    let binder = move |port: Option<u16>| {
        let next = binds.lock().unwrap().pop_front();
        assert_eq!(Some(port), next, "the engine's next UDP bind");
        if port.is_none() {
            return bind_loopback(None);
        }
        held.try_clone()
            .map_err(|e| format!("clone the held UDP socket: {e}"))
    };
    (Arc::new(binder), left)
}

pub(crate) fn mock_manager(dir: &Path, sys: Arc<MockSysNet>) -> (WireGuardManager, Ends) {
    let ends: Ends = Arc::default();
    let opener_ends = Arc::clone(&ends);
    let backend = Backend {
        sys,
        open_tun: Arc::new(move || {
            let (in_tx, in_rx) = mpsc::channel(16);
            let (out_tx, out_rx) = mpsc::channel(16);
            let mut ends = opener_ends.lock().unwrap();
            let name = format!("utun{}", 40 + ends.len());
            ends.push((in_tx, out_rx));
            Ok(OpenedTun::Channel(
                name,
                ChannelTun {
                    inbound: in_rx,
                    outbound: out_tx,
                },
            ))
        }),
        resolve: Backend::host().resolve,
        bind_socket: Arc::new(bind_loopback),
        route_lookup: Arc::new(|_, _| {
            Ok(Some(EndpointRoute {
                out_interface: 4,
                source_ip: Some("192.168.1.180".parse().unwrap()),
            }))
        }),
        if_index: Arc::new(|_| Some(99)),
    };
    (WireGuardManager::with_backend(dir, backend), ends)
}

fn wait_for(mut done: impl FnMut() -> bool) {
    for _ in 0..600 {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("condition not met in time");
}

fn network(address: &str) -> String {
    format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = {address}/32\nDNS = 10.44.0.1, orbit\n\
         [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/16\nEndpoint = 203.0.113.7:51820\n"
    )
}

#[derive(Clone, Default)]
pub(super) struct EngineHooks {
    pub(super) set_qos: Option<fn(qos_class_t, i32) -> i32>,
    pub(super) read_priority: Option<fn() -> io::Result<EnginePriority>>,
    pub(super) dispatch: Option<tracing::Dispatch>,
    pub(super) report_qos: Option<std::sync::mpsc::Sender<qos_class_t>>,
}

pub(super) fn current_qos() -> qos_class_t {
    let mut class = QOS_CLASS_UNSPECIFIED;
    // SAFETY: The calling thread is live, class is writable and the priority output is optional.
    let error = unsafe {
        libc::pthread_get_qos_class_np(libc::pthread_self(), &mut class, std::ptr::null_mut())
    };
    assert_eq!(error, 0, "could not read the current thread's QoS");
    class
}

#[test]
fn engine_thread_qos_is_user_interactive() {
    let dir = tempfile::tempdir().unwrap();
    let (mut wg, _ends) = mock_manager(dir.path(), Arc::default());
    let (tx, rx) = std::sync::mpsc::channel();
    wg.engine_hooks.report_qos = Some(tx);
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.connect("home").unwrap();
    let class = rx.recv_timeout(ENGINE_CMD_TIMEOUT).expect("engine QoS");
    wg.disconnect().unwrap();
    assert!(matches!(class, QOS_CLASS_USER_INTERACTIVE), "{class:?}");
}

#[test]
fn engine_thread_qos_control_thread_is_not_user_interactive() {
    let class = std::thread::Builder::new()
        .name("orbit-wg-utun40".into())
        .spawn(current_qos)
        .unwrap()
        .join()
        .unwrap();
    assert!(!matches!(class, QOS_CLASS_USER_INTERACTIVE), "{class:?}");
}

#[test]
fn engine_thread_priority_kernel_distinguishes_interactive_and_background() {
    fn priority(class: qos_class_t) -> EnginePriority {
        // pthread_join can donate the caller's priority to the background thread.
        // Under a utility clamp that raises it to the same 20 as the interactive
        // thread. Collect the kernel reading before joining either thread.
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            // SAFETY: Each test thread sets its own QoS with a valid class and offset.
            let error = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
            assert_eq!(error, 0, "could not set test thread QoS");
            tx.send(read_engine_priority()).unwrap();
        });
        let reading = rx.recv().expect("test thread sent its priority");
        thread.join().unwrap();
        reading.expect("kernel thread priority")
    }

    let interactive = priority(QOS_CLASS_USER_INTERACTIVE);
    let background = priority(qos_class_t::QOS_CLASS_BACKGROUND);
    assert!(
        interactive.base > background.base,
        "{interactive:?} vs {background:?}"
    );
}

fn uncapped_priority() -> io::Result<EnginePriority> {
    Ok(EnginePriority {
        current: 36,
        base: 37,
        maximum: 63,
    })
}

#[tokio::test]
async fn engine_thread_priority_capped_warns_once_and_keeps_tunnel_running() {
    let events = exchange_with_hooks(
        EngineHooks {
            read_priority: Some(|| {
                Ok(EnginePriority {
                    current: 32,
                    base: 20,
                    maximum: 63,
                })
            }),
            ..Default::default()
        },
        tracing::Level::INFO,
    )
    .await;
    assert_eq!(events.matches("WARN").count(), 1, "{events}");
    assert!(
        events.contains("capped by launchd") && events.contains("ProcessType Interactive"),
        "{events}"
    );
    assert!(events.contains("base=20"), "{events}");
}

#[tokio::test]
async fn engine_thread_priority_interactive_logs_priorities_without_warning() {
    let events = exchange_with_hooks(
        EngineHooks {
            read_priority: Some(uncapped_priority),
            ..Default::default()
        },
        tracing::Level::INFO,
    )
    .await;
    assert!(!events.contains("WARN"), "{events}");
    for field in ["effective priority", "current=36", "base=37", "maximum=63"] {
        assert!(events.contains(field), "{events}");
    }
}

#[tokio::test]
async fn engine_thread_priority_read_failure_warns_once_and_keeps_tunnel_running() {
    let events = exchange_with_hooks(
        EngineHooks {
            read_priority: Some(|| Err(io::Error::other("thread_info failed"))),
            ..Default::default()
        },
        tracing::Level::WARN,
    )
    .await;
    assert_eq!(events.lines().count(), 1, "{events}");
    assert!(
        events.contains("WARN")
            && events.contains("priority")
            && events.contains("thread_info failed"),
        "{events}"
    );
}

#[tokio::test]
async fn engine_thread_qos_refused_request_keeps_tunnel_running() {
    let events = exchange_with_hooks(
        EngineHooks {
            set_qos: Some(|_, _| libc::EPERM),
            read_priority: Some(uncapped_priority),
            ..Default::default()
        },
        tracing::Level::WARN,
    )
    .await;
    assert_eq!(events.lines().count(), 1);
    assert!(events.contains("WARN") && events.contains("QoS"));
}

// Send a real encrypted packet through the engine after its startup diagnostics.
async fn exchange_with_hooks(hooks: EngineHooks, level: tracing::Level) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (mut wg, ends) = mock_manager(dir.path(), Arc::default());
    let log = dir.path().join("engine.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(level)
        .with_writer(fs::File::create(&log).unwrap())
        .finish();
    wg.engine_hooks = hooks;
    wg.engine_hooks.dispatch = Some(tracing::Dispatch::new(subscriber));

    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let endpoint = udp.local_addr().unwrap();
    let hub_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    let mut hub = spawn_side(&hub_cfg, None, udp);
    let cfg = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.1/32\nEndpoint = {endpoint}\n",
        public_of(KEY_B)
    );
    wg.import("home", None, &cfg).unwrap();
    wg.connect("home").unwrap();
    let (input, _output) = ends.lock().unwrap().pop().unwrap();
    let packet = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"still running");
    input.send(packet.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], packet.as_slice());
    wg.disconnect().unwrap();
    hub.cancel.cancel();
    hub.task.await.unwrap().unwrap();

    fs::read_to_string(log).unwrap()
}

#[test]
fn connects_and_disconnects_with_apple_tools_only() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet {
        hub_v4: Some("192.168.1.1".into()),
        ..MockSysNet::default()
    });
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    // A full-tunnel config: the endpoint gets a host route around the tunnel.
    let text = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1, orbit\nMTU = 1400\n\
         [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 0.0.0.0/0\nEndpoint = 203.0.113.7:51820\n"
    );
    // A 32-character network id: no interface name limit applies.
    let id = "a-very-long-orbit-network-id-32c";
    assert_eq!(id.len(), 32);
    wg.import(id, Some("Home"), &text).unwrap();
    wg.connect(id).unwrap();

    assert_eq!(wg.active_id().as_deref(), Some(id));
    assert_eq!(wg.interface().as_deref(), Some("utun40"));
    assert!(wg.list()[0].active);
    let up = sys.commands();
    assert_eq!(
        up,
        [
            "/usr/sbin/scutil <<list State:/Network/Service/orbit-wg-[^/]+/DNS;quit;",
            "/sbin/route -n get -inet default",
            "/sbin/ifconfig utun40 inet 10.44.0.6/32 10.44.0.6 alias",
            "/sbin/ifconfig utun40 mtu 1400",
            "/sbin/ifconfig utun40 up",
            "/sbin/route -q -n add -inet -host 203.0.113.7 192.168.1.1",
            "/sbin/route -q -n add -inet 0.0.0.0/1 -interface utun40",
            "/sbin/route -q -n add -inet 128.0.0.0/1 -interface utun40",
            "/usr/sbin/scutil <<d.init;d.add ServerAddresses * 10.44.0.1;d.add SearchDomains * orbit;\
             d.add SupplementalMatchDomains * orbit;set State:/Network/Service/orbit-wg-utun40/DNS;quit;",
        ]
    );

    wg.disconnect().unwrap();
    assert_eq!(wg.active_id(), None);
    assert_eq!(wg.interface(), None);
    assert_eq!(
        &sys.commands()[up.len()..],
        [
            "/usr/sbin/scutil <<remove State:/Network/Service/orbit-wg-utun40/DNS;quit;",
            "/sbin/route -q -n delete -inet 128.0.0.0/1 -interface utun40",
            "/sbin/route -q -n delete -inet 0.0.0.0/1 -interface utun40",
            "/sbin/route -q -n delete -inet -host 203.0.113.7 192.168.1.1",
        ]
    );
    for cmd in sys.commands() {
        let lower = cmd.to_lowercase();
        assert!(
            !lower.contains("brew") && !lower.contains("wg-quick") && !lower.contains("/usr/local"),
            "{cmd}"
        );
    }
    // A second disconnect has nothing to do.
    let before = sys.commands().len();
    wg.disconnect().unwrap();
    assert_eq!(sys.commands().len(), before);
}

#[test]
fn rolls_back_and_records_nothing_when_setup_fails() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    sys.fail_on.lock().unwrap().push("ServerAddresses".into());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();

    let err = wg.connect("home").unwrap_err();
    assert!(err.contains("mock failure"), "{err}");
    assert_eq!(wg.active_id(), None);
    assert_eq!(wg.interface(), None);
    let cmds = sys.commands();
    assert_eq!(
        cmds.last().map(String::as_str),
        Some("/sbin/route -q -n delete -inet 10.44.0.0/16 -interface utun40"),
        "{cmds:?}"
    );
}

#[test]
fn switching_networks_takes_the_old_tunnel_down_first() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.import("work", None, &network("10.44.0.7")).unwrap();
    wg.connect("home").unwrap();
    wg.connect("work").unwrap();

    assert_eq!(wg.active_id().as_deref(), Some("work"));
    assert_eq!(wg.interface().as_deref(), Some("utun41"));
    let cmds = sys.commands();
    let home_down = cmds
        .iter()
        .position(|c| c.contains("remove State:/Network/Service/orbit-wg-utun40/DNS"))
        .expect("home's DNS key is removed");
    let work_up = cmds
        .iter()
        .position(|c| c.contains("utun41 inet 10.44.0.7/32"))
        .expect("work comes up");
    assert!(home_down < work_up, "{cmds:?}");
}

#[test]
fn a_second_manager_of_the_store_reaches_the_running_tunnel() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.connect("home").unwrap();

    // As `node.remove` cleanup does: a new manager for the same state directory.
    let other = WireGuardManager::new(dir.path());
    assert_eq!(other.interface().as_deref(), Some("utun40"));
    other.disconnect().unwrap();
    assert_eq!(wg.interface(), None);
    assert!(
        sys.commands()
            .iter()
            .any(|c| c.contains("remove State:/Network/Service/orbit-wg-utun40/DNS"))
    );
}

#[test]
fn shutdown_and_drop_tear_down_but_keep_the_active_network() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();

    wg.connect("home").unwrap();
    wg.shutdown();
    assert_eq!(wg.interface(), None);
    assert_eq!(
        wg.active_id().as_deref(),
        Some("home"),
        "the next start restores it"
    );
    let removed = |sys: &MockSysNet, ifname: &str| {
        sys.commands()
            .iter()
            .filter(|c| {
                c.contains(&format!(
                    "remove State:/Network/Service/orbit-wg-{ifname}/DNS"
                ))
            })
            .count()
    };
    assert_eq!(removed(&sys, "utun40"), 1);

    wg.begin_restore().unwrap().run();
    assert_eq!(wg.interface().as_deref(), Some("utun41"));
    let clone = wg.clone();
    drop(wg);
    assert_eq!(removed(&sys, "utun41"), 0, "a live clone keeps the tunnel");
    drop(clone);
    assert_eq!(
        removed(&sys, "utun41"),
        1,
        "dropping the last manager takes the tunnel down"
    );
}

#[test]
fn a_fatal_device_error_tears_the_host_setup_down() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.connect("home").unwrap();

    // Closing the device ends the engine with an error.
    ends.lock().unwrap().clear();
    wait_for(|| {
        sys.commands()
            .iter()
            .any(|c| c.contains("remove State:/Network/Service/orbit-wg-utun40/DNS"))
    });
    // A later disconnect does not tear down twice.
    let before = sys.commands().len();
    wg.disconnect().unwrap();
    assert_eq!(sys.commands().len(), before);
}

#[test]
fn imports_create_and_replace_private_config_files() {
    use std::os::unix::fs::MetadataExt as _;
    let dir = tempfile::tempdir().unwrap();
    let wg = WireGuardManager::new(dir.path());
    let path = wg.conf_path("home");
    let safe = safe();
    wg.import("home", None, &safe).unwrap();
    let first = fs::metadata(&path).unwrap();
    assert_eq!(first.mode() & 0o777, 0o600);

    // A re-import must never write new key material into an older, readable inode.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let replacement = safe.replace(KEY_A, KEY_C);
    wg.import("home", None, &replacement).unwrap();
    let second = fs::metadata(&path).unwrap();
    assert_ne!(first.ino(), second.ino());
    assert_eq!(second.mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
}

#[test]
fn never_stores_or_runs_an_unsafe_config() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, ends) = mock_manager(dir.path(), Arc::clone(&sys));
    let unsafe_config = format!("{}PostUp = touch /tmp/pwned\n", safe());

    assert!(wg.import("home", None, &unsafe_config).is_err());
    assert!(wg.list().is_empty());

    // A config an earlier agent version stored is refused before anything runs.
    wg.import("home", None, &safe()).unwrap();
    fs::write(wg.conf_path("home"), &unsafe_config).unwrap();
    let err = wg.connect("home").unwrap_err();
    assert!(err.contains("must not set PostUp"), "{err}");
    assert!(sys.commands().is_empty(), "{:?}", sys.commands());
    assert!(
        ends.lock().unwrap().is_empty(),
        "no tunnel device was opened"
    );

    // The store gives no path outside itself.
    assert_eq!(
        wg.connect("../home").unwrap_err(),
        "unknown network: ../home"
    );
}

#[test]
fn full_tunnel_ipv6_uses_scoped_hub_and_skips_connected_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet {
        hub_v6: Some("fe80::1%en0".into()),
        ..MockSysNet::default()
    });
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    let text = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = fd44::6/64\nDNS = fd44::1, orbit\nMTU = 1380\n\
         [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = fd44::/64, ::/0\nEndpoint = [2001:db8::7]:51820\n"
    );
    wg.import("v6", Some("IPv6"), &text).unwrap();
    wg.connect("v6").unwrap();

    let up = sys.commands();
    assert_eq!(
        up,
        [
            "/usr/sbin/scutil <<list State:/Network/Service/orbit-wg-[^/]+/DNS;quit;",
            "/sbin/route -n get -inet6 default",
            "/sbin/ifconfig utun40 inet6 fd44::6/64 alias",
            "/sbin/ifconfig utun40 mtu 1380",
            "/sbin/ifconfig utun40 up",
            "/sbin/route -q -n add -inet6 -host 2001:db8::7 fe80::1%en0",
            "/sbin/route -q -n add -inet6 ::/1 -interface utun40",
            "/sbin/route -q -n add -inet6 8000::/1 -interface utun40",
            "/usr/sbin/scutil <<d.init;d.add ServerAddresses * fd44::1;d.add SearchDomains * orbit;\
             d.add SupplementalMatchDomains * orbit;set State:/Network/Service/orbit-wg-utun40/DNS;quit;",
        ]
    );

    wg.disconnect().unwrap();
    assert_eq!(
        &sys.commands()[up.len()..],
        [
            "/usr/sbin/scutil <<remove State:/Network/Service/orbit-wg-utun40/DNS;quit;",
            "/sbin/route -q -n delete -inet6 8000::/1 -interface utun40",
            "/sbin/route -q -n delete -inet6 ::/1 -interface utun40",
            "/sbin/route -q -n delete -inet6 -host 2001:db8::7 fe80::1%en0",
        ]
    );
}

#[test]
fn disconnect_holds_lock_across_stop_and_active_file_removal_against_concurrent_connect() {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug)]
    struct GateSysNet {
        inner: Arc<MockSysNet>,
        paused_once: AtomicBool,
        in_teardown: (Mutex<bool>, Condvar),
        release: (Mutex<bool>, Condvar),
    }

    impl SysNet for GateSysNet {
        fn run(&self, cmd: &sysnet::SysCommand) -> Result<String, String> {
            let stdin = cmd.stdin.as_deref().unwrap_or_default();
            if stdin.starts_with("remove State:/Network/Service/orbit-wg-utun40/DNS")
                && !self.paused_once.swap(true, Ordering::SeqCst)
            {
                {
                    let mut entered = self.in_teardown.0.lock().unwrap();
                    *entered = true;
                    self.in_teardown.1.notify_all();
                }
                let mut go = self.release.0.lock().unwrap();
                while !*go {
                    go = self.release.1.wait(go).unwrap();
                }
            }
            self.inner.run(cmd)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let inner = Arc::new(MockSysNet::default());
    let gate = Arc::new(GateSysNet {
        inner: Arc::clone(&inner),
        paused_once: AtomicBool::new(false),
        in_teardown: (Mutex::new(false), Condvar::new()),
        release: (Mutex::new(false), Condvar::new()),
    });
    let ends: Ends = Arc::default();
    let opener_ends = Arc::clone(&ends);
    let backend = Backend {
        sys: Arc::clone(&gate) as Arc<dyn SysNet>,
        open_tun: Arc::new(move || {
            let (in_tx, in_rx) = mpsc::channel(16);
            let (out_tx, out_rx) = mpsc::channel(16);
            let mut ends = opener_ends.lock().unwrap();
            let name = format!("utun{}", 40 + ends.len());
            ends.push((in_tx, out_rx));
            Ok(OpenedTun::Channel(
                name,
                ChannelTun {
                    inbound: in_rx,
                    outbound: out_tx,
                },
            ))
        }),
        resolve: Backend::host().resolve,
        bind_socket: Arc::new(bind_udp),
        route_lookup: Arc::new(|_, _| Ok(None)),
        if_index: Arc::new(|_| Some(99)),
    };
    let wg = WireGuardManager::with_backend(dir.path(), backend);
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.import("work", None, &network("10.44.0.7")).unwrap();
    wg.connect("home").unwrap();

    // Start disconnect; it will pause inside `stop()` while holding `self.lock()`.
    let wg_disc = wg.clone();
    let disc_thread = std::thread::spawn(move || wg_disc.disconnect());
    {
        let mut entered = gate.in_teardown.0.lock().unwrap();
        while !*entered {
            entered = gate.in_teardown.1.wait(entered).unwrap();
        }
    }

    // Launch a concurrent `connect("work")` while `disconnect()` is mid-teardown.
    let wg_conn = wg.clone();
    let conn_started = Arc::new(AtomicBool::new(false));
    let conn_started_bg = Arc::clone(&conn_started);
    let conn_thread = std::thread::spawn(move || {
        conn_started_bg.store(true, Ordering::SeqCst);
        wg_conn.connect("work")
    });
    wait_for(|| conn_started.load(Ordering::SeqCst));
    // Give `connect("work")` time to block on `self.lock()`.
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !inner.commands().iter().any(|c| c.contains("utun41")),
        "connect must block until disconnect finishes stop() and active_file removal"
    );

    // Let `disconnect()` finish.
    {
        let mut go = gate.release.0.lock().unwrap();
        *go = true;
        gate.release.1.notify_all();
    }
    disc_thread.join().unwrap().unwrap();
    conn_thread.join().unwrap().unwrap();

    // `work` must still be active and running; `disconnect()` must NOT have removed `work`'s active file.
    assert_eq!(wg.active_id().as_deref(), Some("work"));
    assert_eq!(wg.interface().as_deref(), Some("utun41"));
    let cmds = inner.commands();
    let home_down = cmds
        .iter()
        .position(|c| c.contains("remove State:/Network/Service/orbit-wg-utun40/DNS"))
        .unwrap();
    let work_up = cmds
        .iter()
        .position(|c| c.contains("utun41 inet 10.44.0.7/32"))
        .unwrap();
    assert!(home_down < work_up, "{cmds:?}");
}

// --- The real data plane over loopback ---------------------------------------------------------------------------

fn secret_of(private_b64: &str) -> StaticSecret {
    let bytes: [u8; 32] = base64::engine::general_purpose::STANDARD
        .decode(private_b64)
        .unwrap()
        .try_into()
        .unwrap();
    StaticSecret::from(bytes)
}

fn public_of(private_b64: &str) -> String {
    let public = PublicKey::from(&secret_of(private_b64));
    base64::engine::general_purpose::STANDARD.encode(public.as_bytes())
}

fn ipv4_packet(src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = u16::try_from(20 + payload.len()).unwrap();
    let mut p = vec![0x45, 0, 0, 0, 0, 0, 0x40, 0, 64, 17, 0, 0];
    p[2..4].copy_from_slice(&total.to_be_bytes());
    p.extend_from_slice(&src);
    p.extend_from_slice(&dst);
    p.extend_from_slice(payload);
    p
}

fn ipv6_packet(src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8]) -> Vec<u8> {
    let len = u16::try_from(payload.len()).unwrap();
    let mut p = vec![0x60, 0, 0, 0];
    p.extend_from_slice(&len.to_be_bytes());
    p.extend_from_slice(&[17, 64]);
    p.extend_from_slice(&src.octets());
    p.extend_from_slice(&dst.octets());
    p.extend_from_slice(payload);
    p
}

struct Side {
    to_engine: mpsc::Sender<Vec<u8>>,
    from_engine: mpsc::Receiver<Vec<u8>>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<io::Result<()>>,
}

fn spawn_side(text: &str, endpoint: Option<SocketAddr>, udp: tokio::net::UdpSocket) -> Side {
    let cfg = parse_config(text).unwrap();
    let (in_tx, in_rx) = mpsc::channel(16);
    let (out_tx, out_rx) = mpsc::channel(16);
    let tun = TunDevice::Channel(ChannelTun {
        inbound: in_rx,
        outbound: out_tx,
    });
    let engine = Engine::new(&cfg, &[endpoint], tun, udp);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(engine.run(cancel.clone()));
    Side {
        to_engine: in_tx,
        from_engine: out_rx,
        cancel,
        task,
    }
}

async fn next(side: &mut Side) -> Vec<u8> {
    tokio::time::timeout(Duration::from_secs(10), side.from_engine.recv())
        .await
        .expect("a packet within 10 seconds")
        .expect("the engine is running")
}

#[tokio::test]
async fn two_engines_complete_a_handshake_and_carry_ipv4_and_ipv6_both_ways() {
    let udp_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr_b = udp_b.local_addr().unwrap();

    let config_a = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.1/32, fd44::1/128\n\
         [Peer]\nPublicKey = {}\nPresharedKey = {KEY_C}\nAllowedIPs = 10.44.0.2/32, fd44::2/128\nEndpoint = {addr_b}\n",
        public_of(KEY_B)
    );
    // B has no endpoint for A: it learns it from A's authenticated handshake.
    let config_b = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.2/32, fd44::2/128\n\
         [Peer]\nPublicKey = {}\nPresharedKey = {KEY_C}\nAllowedIPs = 10.44.0.1/32, fd44::1/128\n",
        public_of(KEY_A)
    );
    let mut a = spawn_side(&config_a, Some(addr_b), udp_a);
    let mut b = spawn_side(&config_b, None, udp_b);

    // IPv4, A to B: queued during the handshake, then sent encrypted.
    let ping = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 2], b"hello over wireguard");
    a.to_engine.send(ping.clone()).await.unwrap();
    let got = next(&mut b).await;
    assert_eq!(got[..4], [0, 0, 0, 2], "AF_INET utun header");
    assert_eq!(got[4..], ping[..]);

    // The reply, B to A, over the session B learned.
    let pong = ipv4_packet([10, 44, 0, 2], [10, 44, 0, 1], b"hello back");
    b.to_engine.send(pong.clone()).await.unwrap();
    let got = next(&mut a).await;
    assert_eq!(got[..4], [0, 0, 0, 2]);
    assert_eq!(got[4..], pong[..]);

    // IPv6 both ways.
    let (v6a, v6b): (Ipv6Addr, Ipv6Addr) = ("fd44::1".parse().unwrap(), "fd44::2".parse().unwrap());
    let ping6 = ipv6_packet(v6a, v6b, b"six");
    a.to_engine.send(ping6.clone()).await.unwrap();
    let got = next(&mut b).await;
    assert_eq!(got[..4], [0, 0, 0, 30], "AF_INET6 utun header");
    assert_eq!(got[4..], ping6[..]);
    let pong6 = ipv6_packet(v6b, v6a, b"six back");
    b.to_engine.send(pong6.clone()).await.unwrap();
    assert_eq!(next(&mut a).await[4..], pong6[..]);

    // A packet whose source lies outside A's AllowedIPs on B is dropped; the next good one still arrives.
    let spoofed = ipv4_packet([10, 44, 0, 99], [10, 44, 0, 2], b"spoofed");
    a.to_engine.send(spoofed).await.unwrap();
    let good = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 2], b"genuine");
    a.to_engine.send(good.clone()).await.unwrap();
    assert_eq!(next(&mut b).await[4..], good[..]);

    // A packet for no peer goes nowhere.
    let stray = ipv4_packet([10, 44, 0, 1], [192, 0, 2, 1], b"nowhere");
    a.to_engine.send(stray).await.unwrap();

    for side in [a, b] {
        side.cancel.cancel();
        side.task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn an_engine_ignores_traffic_from_an_unknown_key() {
    let udp_a = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr_b = udp_b.local_addr().unwrap();
    // A knows B, but B expects a different peer key (C's).
    let config_a = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.2/32\nEndpoint = {addr_b}\n",
        public_of(KEY_B)
    );
    let config_b = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.2/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.1/32\n",
        public_of(KEY_C)
    );
    let a = spawn_side(&config_a, Some(addr_b), udp_a);
    let mut b = spawn_side(&config_b, None, udp_b);
    a.to_engine
        .send(ipv4_packet([10, 44, 0, 1], [10, 44, 0, 2], b"x"))
        .await
        .unwrap();
    let res = tokio::time::timeout(Duration::from_millis(1500), b.from_engine.recv()).await;
    assert!(res.is_err(), "B delivered a packet from an unknown key");
    for side in [a, b] {
        side.cancel.cancel();
        side.task.await.unwrap().unwrap();
    }
}

/// A resolver that blocks every lookup until [`StalledResolver::release`], then answers with `answer`.
#[derive(Default)]
pub(crate) struct StalledResolver {
    released: Mutex<bool>,
    wake: Condvar,
    pub(crate) calls: std::sync::atomic::AtomicUsize,
}

impl StalledResolver {
    pub(crate) fn resolver(
        self: &Arc<Self>,
        answer: SocketAddr,
    ) -> impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static {
        let this = Arc::clone(self);
        move |_, _| {
            this.calls.fetch_add(1, Ordering::SeqCst);
            let mut released = this.released.lock().unwrap();
            while !*released {
                released = this.wake.wait(released).unwrap();
            }
            Ok(vec![answer])
        }
    }

    pub(crate) fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }

    pub(crate) fn wait_for_call(&self) {
        wait_for(|| self.calls.load(Ordering::SeqCst) > 0);
    }
}

/// A network whose peer endpoint is a name, so connecting it resolves first.
pub(crate) fn named_network(address: &str) -> String {
    format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = {address}/32\n\
         [Peer]\nPublicKey = {KEY_B}\nAllowedIPs = 10.44.0.0/16\nEndpoint = peer.orbit-test.invalid:51820\n"
    )
}

#[test]
fn a_disconnect_wins_over_a_restore_still_resolving() {
    let dir = tempfile::tempdir().unwrap();
    let stall = Arc::new(StalledResolver::default());
    let (wg, sys, _ends) = WireGuardManager::mock_with_resolver_for_test(
        dir.path(),
        stall.resolver("192.0.2.10:51820".parse().unwrap()),
    );
    wg.import("home", None, &named_network("10.44.0.6"))
        .unwrap();
    std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();

    let restore = wg.begin_restore().expect("a network is selected");
    let pending = std::thread::spawn(move || restore.run());
    stall.wait_for_call();

    // The lookup does not hold the slot: the disconnect answers at once.
    wg.disconnect().unwrap();
    stall.release();
    pending.join().unwrap();

    assert_eq!(wg.interface(), None, "the stale restore brought nothing up");
    assert_eq!(wg.active_id(), None, "the disconnect stays recorded");
    assert!(
        sys.commands().is_empty(),
        "the stale restore touched no route or DNS: {:?}",
        sys.commands()
    );
}

#[test]
fn a_newer_connect_wins_over_a_restore_still_resolving() {
    let dir = tempfile::tempdir().unwrap();
    let stall = Arc::new(StalledResolver::default());
    let (wg, _sys, _ends) = WireGuardManager::mock_with_resolver_for_test(
        dir.path(),
        stall.resolver("192.0.2.10:51820".parse().unwrap()),
    );
    wg.import("home", None, &named_network("10.44.0.6"))
        .unwrap();
    wg.import("work", None, &network("10.45.0.6")).unwrap();
    std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();

    let restore = wg.begin_restore().unwrap();
    let pending = std::thread::spawn(move || restore.run());
    stall.wait_for_call();
    assert_eq!(wg.connect("work").unwrap(), "utun40");
    stall.release();
    pending.join().unwrap();

    assert_eq!(wg.active_id().as_deref(), Some("work"));
    assert_eq!(
        wg.interface().as_deref(),
        Some("utun40"),
        "the restore did not replace it"
    );
}

#[test]
fn a_failed_restore_keeps_the_network_selected() {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();
    sys.fail_on.lock().unwrap().push("ServerAddresses".into());

    wg.begin_restore().unwrap().run();
    assert_eq!(wg.interface(), None);
    assert_eq!(wg.active_id().as_deref(), Some("home"));

    sys.fail_on.lock().unwrap().clear();
    assert_eq!(wg.connect("home").unwrap(), "utun41", "a retry connects");
}

#[test]
fn a_disconnect_does_not_wait_for_the_engine_to_resolve_its_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let stall = Arc::new(StalledResolver::default());
    let stalled = stall.resolver("192.0.2.10:51820".parse().unwrap());
    let first = std::sync::atomic::AtomicBool::new(true);
    // The connect's lookup fails, so the engine resolves the name again; that lookup stalls.
    let (wg, _sys, _ends) =
        WireGuardManager::mock_with_resolver_for_test(dir.path(), move |host, port| {
            if first.swap(false, Ordering::SeqCst) {
                return Err(io::Error::other("no answer"));
            }
            stalled(host, port)
        });
    wg.import("home", None, &named_network("10.44.0.6"))
        .unwrap();
    wg.connect("home").unwrap();
    stall.wait_for_call();

    let started = std::time::Instant::now();
    wg.disconnect().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "disconnect took {:?}",
        started.elapsed()
    );
    assert_eq!(wg.interface(), None);
    stall.release();
    assert_eq!(wg.connect("home").unwrap(), "utun41", "a retry connects");
}

/// Runs the controller's loop over the manager's own phases until `key`, whose probe is answered or about to be, has
/// its LAN path, and proves that the engine's confirmation put it there.
///
/// The loop gets no settle deadline, so nothing here depends on how long the probe has already run. The manager's own
/// controller is `lan_controller_wakes_on_the_engines_confirmation`.
async fn await_promotion(wg: &WireGuardManager, key: &str) {
    use orbit_proto::state::WireGuardPeerPath;

    let on_lan = || {
        wg.observe().unwrap().peers.unwrap().iter().any(|peer| {
            peer.public_key == key
                && peer.last_handshake_at.is_some()
                && peer.path == Some(WireGuardPeerPath::Lan)
        })
    };
    let changed = Arc::new(Notify::new());
    let promoted_by = Mutex::new(None);
    let run = orbit_agent::lan_controller::run_with_confirmations(
        wg.tunnel_up_notify(),
        mpsc::channel(1).1,
        Arc::clone(&wg.active.probe_confirmed),
        Arc::clone(&changed),
        CancellationToken::new(),
        |phase| {
            let update = wg.run_lan_phase(phase).map(|update| (None, update.changed));
            if on_lan() {
                promoted_by.lock().unwrap().get_or_insert(phase);
            }
            std::future::ready(update)
        },
    );
    // The loop reports each change once the phase that made it is over.
    let reported = async {
        loop {
            changed.notified().await;
            if promoted_by.lock().unwrap().is_some() {
                break;
            }
        }
    };
    or_hung(async {
        tokio::select! {
            () = run => unreachable!("nothing stops the loop"),
            () = reported => {}
        }
    })
    .await;
    assert_eq!(*promoted_by.lock().unwrap(), Some(LanPhase::Confirm));
}

#[tokio::test]
async fn lan_controller_wakes_on_the_engines_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let LanFixture { wg, .. } = lan_manager(dir.path(), KEY_A, 6);
    // The connect's own wake, so that only a confirmation is left to wake the controller.
    assert_probe_requested(&wg);
    let changed = Arc::new(Notify::new());
    let stop = CancellationToken::new();
    let task = controller(&wg, Arc::clone(&changed), &stop);
    // The controller reports its first probe and waits for its next wake in one step.
    or_hung(changed.notified()).await;
    let confirmed = &wg.active.probe_confirmed;
    confirmed.notify_one();
    assert_eq!(
        confirmed.notified().now_or_never(),
        None,
        "the waiting controller takes the confirmation"
    );
    stop.cancel();
    task.await.unwrap();
    wg.shutdown();
}

async fn with_promoted_peer(check: impl FnOnce(&WireGuardManager, &MockSysNet, &[String])) {
    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (wg, _ends) = mock_manager(dir.path(), Arc::clone(&sys));
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    wg.connect("home").unwrap();
    let profile_commands = sys.commands();
    let handle = wg.current_handle().unwrap();
    let ip = "10.44.0.10".parse().unwrap();
    let key = public_of(KEY_C);
    let lan = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let route = EndpointRoute {
        out_interface: 4,
        source_ip: Some("192.168.1.180".parse().unwrap()),
    };
    wg.apply_lan_peers_order(&WireGuardLanPeers {
        lan_peers: vec![orbit_proto::lan_route::LanPeer {
            name: "studio".into(),
            public_key: key.clone(),
            endpoint: lan.local_addr().unwrap().to_string(),
            allowed_ips: format!("{ip}/32"),
        }],
        ..Default::default()
    })
    .unwrap();

    engine::tests::answer_lan_probe(&lan, KEY_C).await;
    await_promotion(&wg, &key).await;
    assert_eq!(
        handle.snapshot().unwrap().live_lan_peers[0].promoted_ip,
        Some(ip)
    );
    assert_eq!(
        handle.lan_routes.lock().unwrap().recorded_routes.get(&key),
        Some(&route)
    );
    assert!(!wg.dir.join("lan-routes.json").exists());
    check(&wg, &sys, &profile_commands);
    wg.disconnect().unwrap();
}

#[tokio::test]
async fn no_host_routes_promote_adds_no_os_route() {
    with_promoted_peer(|_, sys, profile_commands| {
        assert_eq!(sys.commands(), profile_commands);
    })
    .await;
}

#[tokio::test]
async fn no_host_routes_demote_removes_no_os_route() {
    with_promoted_peer(|wg, sys, profile_commands| {
        wg.apply_lan_peers_order(&WireGuardLanPeers::default())
            .unwrap();
        let handle = wg.current_handle().unwrap();
        assert!(handle.snapshot().unwrap().live_lan_peers.is_empty());
        assert!(handle.lan_routes.lock().unwrap().recorded_routes.is_empty());
        assert_eq!(sys.commands(), profile_commands);
    })
    .await;
}

#[test]
fn no_host_routes_leftover_file_deleted_on_start() {
    let dir = tempfile::tempdir().unwrap();
    let (wg, _ends) = mock_manager(dir.path(), Arc::default());
    wg.import("home", None, &network("10.44.0.6")).unwrap();
    let leftover = wg.dir.join("lan-routes.json");
    fs::write(&leftover, b"stale").unwrap();
    wg.connect("home").unwrap();
    assert!(!leftover.exists());
    wg.disconnect().unwrap();
}

#[tokio::test]
async fn lan_peers_rebind_probe_promote_demote_and_preserve_hub_over_loopback() {
    use orbit_proto::lan_route::LanPeer;
    use orbit_proto::state::WireGuardPeerPath;

    let hub_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_udp.local_addr().unwrap();
    let lan_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lan_addr = lan_udp.local_addr().unwrap();

    let hub_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    let lan_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_C}\nAddress = 10.44.0.10/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    let mut hub = spawn_side(&hub_cfg, None, hub_udp);
    let mut lan_peer_side = spawn_side(&lan_cfg, None, lan_udp);

    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let current_route: Arc<Mutex<Option<EndpointRoute>>> =
        Arc::new(Mutex::new(Some(EndpointRoute {
            out_interface: 4,
            source_ip: Some("192.168.1.180".parse().unwrap()),
        })));
    let route_slot = Arc::clone(&current_route);
    let held = bind_loopback(None).unwrap();
    let fixed_port = held.local_addr().unwrap().port();
    // The connect, the order's rebind, and the empty order's return to an open port.
    let (bind_socket, binds_left) = bind_as_expected(held, [None, Some(fixed_port), None]);
    let (base_wg, ends) = mock_manager(dir.path(), Arc::clone(&sys));
    let backend = Backend {
        bind_socket,
        route_lookup: Arc::new(move |_, _| Ok(route_slot.lock().unwrap().clone())),
        ..base_wg.backend.clone()
    };
    let wg = WireGuardManager::with_backend(dir.path(), backend);

    let mac_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1, orbit\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {hub_addr}\nPersistentKeepalive = 25\n",
        public_of(KEY_B)
    );
    wg.import("home", None, &mac_cfg).unwrap();
    wg.connect("home").unwrap();
    let profile_commands = sys.commands();

    // Establish hub session and verify initial packet goes via hub.
    let (mac_in, mut mac_out) = ends.lock().unwrap().pop().unwrap();
    let ping_hub = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"via-hub-initial");
    mac_in.send(ping_hub.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_hub.as_slice());

    // Apply `node.wireguard_lan_peers`: rebinds UDP socket to `fixed_port` and probes `lan_peer_side`.
    let order = WireGuardLanPeers {
        lan_ip: None,
        listen_port: Some(fixed_port),
        lan_peers: vec![LanPeer {
            name: "beast".into(),
            public_key: public_of(KEY_C),
            endpoint: lan_addr.to_string(),
            allowed_ips: "10.44.0.10/32".into(),
        }],
    };
    let reply = wg.apply_lan_peers_order(&order).unwrap();
    assert_eq!(reply["listen_port"], fixed_port);
    assert_eq!(reply["applied"], true);
    assert_eq!(reply["probing"], true);

    // Hub session stayed up across rebind: hub still receives traffic cleanly.
    let ping_hub_after = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"via-hub-after-rebind");
    mac_in.send(ping_hub_after.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_hub_after.as_slice());

    // While the controller is stopped, traffic to 10.44.0.10 still goes to the hub.
    let ping_probing = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], b"while-probing");
    mac_in.send(ping_probing.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_probing.as_slice());

    let lan_pub = public_of(KEY_C);
    let mut handshook = false;
    for _ in 0..400 {
        if wg.observe().is_some_and(|obs| {
            obs.peers.unwrap_or_default().iter().any(|p| {
                p.public_key == lan_pub
                    && p.last_handshake_at.is_some()
                    && p.path == Some(WireGuardPeerPath::Hub)
            })
        }) {
            handshook = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        handshook,
        "LAN peer probe handshake did not complete in time"
    );
    await_promotion(&wg, &lan_pub).await;

    assert!(!wg.dir.join("lan-routes.json").exists());
    assert_eq!(sys.commands(), profile_commands);
    let obs = wg.observe().unwrap();
    let peers = obs.peers.unwrap();
    let hub_obs = peers
        .iter()
        .find(|p| p.public_key == public_of(KEY_B))
        .unwrap();
    let lan_obs = peers.iter().find(|p| p.public_key == lan_pub).unwrap();
    assert_eq!(hub_obs.path, None);
    assert_eq!(lan_obs.path, Some(WireGuardPeerPath::Lan));

    // Traffic to 10.44.0.10 now flows directly over the LAN peer (both directions).
    let ping_lan = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], b"direct-lan");
    mac_in.send(ping_lan.clone()).await.unwrap();
    assert_eq!(&next(&mut lan_peer_side).await[4..], ping_lan.as_slice());
    let pong_lan = ipv4_packet([10, 44, 0, 10], [10, 44, 0, 6], b"direct-lan-reply");
    lan_peer_side
        .to_engine
        .send(pong_lan.clone())
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), mac_out.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got[4..], pong_lan.as_slice());

    // Simulate network change: source IP changed -> probe immediately demotes `/32` back to hub.
    *current_route.lock().unwrap() = Some(EndpointRoute {
        out_interface: 4,
        source_ip: Some("172.20.10.3".parse().unwrap()),
    });
    assert_eq!(
        wg.run_lan_phase(LanPhase::Probe).unwrap().outcome,
        ProbeOutcome::NeedsSettle
    );
    assert_eq!(sys.commands(), profile_commands);
    let ping_fallback = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], b"back-to-hub");
    mac_in.send(ping_fallback.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_fallback.as_slice());

    // Empty order clears all LAN peers while keeping the hub tunnel up.
    wg.apply_lan_peers_order(&WireGuardLanPeers::default())
        .unwrap();
    let obs = wg.observe().unwrap();
    assert_eq!(obs.peers.unwrap().len(), 1, "only hub peer remains");
    let ping_hub_final = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"hub-still-up");
    mac_in.send(ping_hub_final.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_hub_final.as_slice());

    wg.disconnect().unwrap();
    assert!(binds_left.lock().unwrap().is_empty());
    hub.cancel.cancel();
    lan_peer_side.cancel.cancel();
    hub.task.await.unwrap().unwrap();
    lan_peer_side.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn failed_rebind_on_empty_order_still_clears_dynamic_peers_and_keeps_hub_up() {
    use orbit_proto::lan_route::LanPeer;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let hub_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_udp.local_addr().unwrap();
    let lan_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lan_addr = lan_udp.local_addr().unwrap();
    // Keep the port reserved until the engine takes the socket on the first rebind.
    let fixed_socket = bind_loopback(None).unwrap();
    let fixed_port = fixed_socket.local_addr().unwrap().port();
    let fixed_socket = Mutex::new(Some(fixed_socket));

    let hub_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    let mut hub = spawn_side(&hub_cfg, None, hub_udp);

    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let fail_rebind = Arc::new(AtomicBool::new(false));
    let fail_rebind_c = Arc::clone(&fail_rebind);
    let (base_wg, ends) = mock_manager(dir.path(), Arc::clone(&sys));
    let backend = Backend {
        bind_socket: Arc::new(move |port| {
            if fail_rebind_c.load(AtomicOrdering::SeqCst) {
                return Err("injected bind failure".into());
            }
            if port == Some(fixed_port) {
                return Ok(fixed_socket.lock().unwrap().take().unwrap());
            }
            bind_loopback(port)
        }),
        ..base_wg.backend.clone()
    };
    let wg = WireGuardManager::with_backend(dir.path(), backend);

    let mac_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1, orbit\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {hub_addr}\nPersistentKeepalive = 25\n",
        public_of(KEY_B)
    );
    wg.import("home", None, &mac_cfg).unwrap();
    wg.connect("home").unwrap();
    let profile_commands = sys.commands();

    let (mac_in, _mac_out) = ends.lock().unwrap().pop().unwrap();
    let ping_hub = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"hub-before");
    mac_in.send(ping_hub.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_hub.as_slice());

    // Promote a LAN peer on `fixed_port`.
    let order = WireGuardLanPeers {
        lan_ip: None,
        listen_port: Some(fixed_port),
        lan_peers: vec![LanPeer {
            name: "beast".into(),
            public_key: public_of(KEY_C),
            endpoint: lan_addr.to_string(),
            allowed_ips: "10.44.0.10/32".into(),
        }],
    };
    let reply = wg.apply_lan_peers_order(&order).unwrap();
    assert_eq!(reply["listen_port"], fixed_port);

    // The order probes before rebinding, then retries from the fixed port. Discard
    // the obsolete initiation and finish the new handshake before timing promotion.
    let (initial, old_addr) = engine::tests::receive_from(&lan_udp).await;
    assert_ne!(old_addr.port(), fixed_port);
    assert!(matches!(
        boringtun::noise::Tunn::parse_incoming_packet(&initial),
        Ok(boringtun::noise::Packet::HandshakeInit(_))
    ));
    let rebound = engine::tests::answer_lan_probe(&lan_udp, KEY_C).await;
    assert_eq!(rebound.port(), fixed_port);
    await_promotion(&wg, &public_of(KEY_C)).await;

    // Now inject a rebind failure and send an empty order (`listen_port: None, lan_peers: []`).
    fail_rebind.store(true, AtomicOrdering::SeqCst);
    let err = wg
        .apply_lan_peers_order(&WireGuardLanPeers::default())
        .unwrap_err();
    assert_eq!(err.code(), "wireguard.lan_peers_apply_failed", "{err}");

    // The dynamic peer is gone despite the rebind failure.
    assert_eq!(sys.commands(), profile_commands);
    let obs = wg.observe().unwrap();
    assert_eq!(obs.peers.unwrap().len(), 1, "only hub peer remains");
    // Failed port transition was NOT recorded as applied: persisted `listen_port` stays `Some(fixed_port)`.
    let persisted = wg.load_lan_peers();
    assert!(persisted.lan_peers.is_empty());
    assert_eq!(persisted.listen_port, Some(fixed_port));

    // Traffic to 10.44.0.10 and hub keeps working on the existing socket and hub session.
    let ping_after = ipv4_packet(
        [10, 44, 0, 6],
        [10, 44, 0, 10],
        b"via-hub-after-rebind-fail",
    );
    mac_in.send(ping_after.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_after.as_slice());

    wg.disconnect().unwrap();
    hub.cancel.cancel();
    hub.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn remote_initiated_handshake_before_probe_promotes_and_preserves_hub_stats() {
    use orbit_proto::lan_route::LanPeer;
    use orbit_proto::state::WireGuardPeerPath;

    let hub_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hub_addr = hub_udp.local_addr().unwrap();
    let lan_udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let lan_addr = lan_udp.local_addr().unwrap();
    let held = bind_loopback(None).unwrap();
    let fixed_port = held.local_addr().unwrap().port();
    // The profile and the order name the same port, so only the connect binds it.
    let (bind_socket, binds_left) = bind_as_expected(held, [Some(fixed_port)]);
    let mac_addr: SocketAddr = format!("127.0.0.1:{fixed_port}").parse().unwrap();

    let hub_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    let lan_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_C}\nAddress = 10.44.0.10/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\nEndpoint = {mac_addr}\nPersistentKeepalive = 25\n",
        public_of(KEY_A)
    );
    let mut hub = spawn_side(&hub_cfg, None, hub_udp);
    let mut remote = spawn_side(&lan_cfg, Some(mac_addr), lan_udp);

    let dir = tempfile::tempdir().unwrap();
    let sys = Arc::new(MockSysNet::default());
    let (base_wg, ends) = mock_manager(dir.path(), Arc::clone(&sys));
    let backend = Backend {
        bind_socket,
        ..base_wg.backend.clone()
    };
    let wg = WireGuardManager::with_backend(dir.path(), backend);

    let mac_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\nListenPort = {fixed_port}\nDNS = 10.44.0.1, orbit\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {hub_addr}\nPersistentKeepalive = 25\n",
        public_of(KEY_B)
    );
    wg.import("home", None, &mac_cfg).unwrap();
    wg.connect("home").unwrap();

    // Establish hub traffic and record hub stats before LAN probing.
    let (mac_in, mut mac_out) = ends.lock().unwrap().pop().unwrap();
    let ping_hub = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"hub-ping");
    mac_in.send(ping_hub.clone()).await.unwrap();
    assert_eq!(&next(&mut hub).await[4..], ping_hub.as_slice());
    let pong_hub = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 6], b"hub-pong");
    hub.to_engine.send(pong_hub.clone()).await.unwrap();
    let got_hub = tokio::time::timeout(Duration::from_secs(5), mac_out.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got_hub[4..], pong_hub.as_slice());

    let hub_pub = public_of(KEY_B);
    let hub_before = wg
        .observe()
        .unwrap()
        .peers
        .unwrap()
        .into_iter()
        .find(|p| p.public_key == hub_pub)
        .unwrap();
    assert_eq!(hub_before.path, None);
    assert_eq!(
        hub_before.rx_bytes,
        Some(u64::try_from(pong_hub.len()).unwrap())
    );
    assert_eq!(
        hub_before.tx_bytes,
        Some(u64::try_from(ping_hub.len()).unwrap())
    );

    // Remote initiates toward the Mac BEFORE the Mac starts its LAN peer probe.
    let trigger_pkt = ipv4_packet([10, 44, 0, 10], [10, 44, 0, 6], b"remote-first");
    remote.to_engine.send(trigger_pkt).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Now the Mac starts its LAN peer probe.
    let order = WireGuardLanPeers {
        lan_ip: None,
        listen_port: Some(fixed_port),
        lan_peers: vec![LanPeer {
            name: "studio".into(),
            public_key: public_of(KEY_C),
            endpoint: lan_addr.to_string(),
            allowed_ips: "10.44.0.10/32".into(),
        }],
    };
    wg.apply_lan_peers_order(&order).unwrap();

    let lan_pub = public_of(KEY_C);
    await_promotion(&wg, &lan_pub).await;
    let obs = wg.observe().unwrap();
    let peers = obs.peers.unwrap();
    let lan_obs = peers.iter().find(|p| p.public_key == lan_pub).unwrap();
    let hub_after = peers.iter().find(|p| p.public_key == hub_pub).unwrap();
    assert_eq!(lan_obs.path, Some(WireGuardPeerPath::Lan));
    assert_eq!(hub_after.path, None);
    assert_eq!(hub_after.rx_bytes, hub_before.rx_bytes);
    assert_eq!(hub_after.tx_bytes, hub_before.tx_bytes);

    // Direct LAN traffic flows both ways after promotion.
    let ping_lan = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], b"direct-both");
    // Both sides start handshakes here. When they cross, WireGuard drops what was sent on the session that lost, so the
    // Mac sends until a packet arrives.
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let delivered = or_hung(async {
        loop {
            tokio::select! {
                _ = tick.tick() => mac_in.send(ping_lan.clone()).await.unwrap(),
                packet = remote.from_engine.recv() => break packet.unwrap(),
            }
        }
    })
    .await;
    assert_eq!(&delivered[4..], ping_lan.as_slice());
    // An engine whose device is full never sees its cancel. Nobody reads the rest of what the Mac sent.
    drop(remote.from_engine);

    wg.disconnect().unwrap();
    assert!(binds_left.lock().unwrap().is_empty());
    hub.cancel.cancel();
    remote.cancel.cancel();
    hub.task.await.unwrap().unwrap();
    remote.task.await.unwrap().unwrap();
}

/// On the real clock. `lan_restart_by_hand_static_peer_handshakes_at_start` proves the same steps in order without one.
#[tokio::test]
#[ignore = "wall-clock: static handshake and traffic within two seconds"]
async fn lan_restart_static_peer_handshakes_at_start() {
    let client = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let hub = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = hub.local_addr().unwrap();
    let client_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {addr}\nPersistentKeepalive = 25\n",
        public_of(KEY_B)
    );
    let hub_cfg = format!(
        "[Interface]\nPrivateKey = {KEY_B}\nAddress = 10.44.0.1/32\n\
         [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.6/32\n",
        public_of(KEY_A)
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut client = spawn_side(&client_cfg, Some(addr), client);
        // Leave the initiation queued for the real responder.
        let mut buf = [0; 256];
        let (len, _) = hub.peek_from(&mut buf).await.unwrap();
        assert!(matches!(
            Tunn::parse_incoming_packet(&buf[..len]),
            Ok(Packet::HandshakeInit(_))
        ));
        let mut hub = spawn_side(&hub_cfg, None, hub);
        let ping = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 1], b"to hub");
        let pong = ipv4_packet([10, 44, 0, 1], [10, 44, 0, 6], b"from hub");
        client.to_engine.send(ping.clone()).await.unwrap();
        assert_eq!(next(&mut hub).await[4..], ping);
        hub.to_engine.send(pong.clone()).await.unwrap();
        assert_eq!(next(&mut client).await[4..], pong);
        for side in [client, hub] {
            side.cancel.cancel();
            side.task.await.unwrap().unwrap();
        }
    })
    .await
    .expect("static initiation and bidirectional traffic within two seconds");
}

fn loopback_peer(key: String, port: u16, host: u8) -> orbit_proto::lan_route::LanPeer {
    orbit_proto::lan_route::LanPeer {
        name: format!("mac-{host}"),
        public_key: key,
        endpoint: format!("127.0.0.1:{port}"),
        allowed_ips: format!("10.44.0.{host}/32"),
    }
}

/// A connected manager that owns one loopback UDP port for the whole test, so no parallel test can take the port between
/// a shutdown and the restore that needs it back.
struct LanFixture {
    wg: WireGuardManager,
    ends: Ends,
    held: std::net::UdpSocket,
}

impl LanFixture {
    /// A clone of the held socket, for a test that sends from the engine's own port.
    fn socket(&self) -> std::net::UdpSocket {
        self.held.try_clone().unwrap()
    }
}

fn lan_manager(dir: &Path, key: &str, host: u8) -> LanFixture {
    // No reachable hub. Delivery proves the dynamic /32 won in both directions.
    let profile = format!(
        "[Interface]\nPrivateKey = {key}\nAddress = 10.44.0.{host}/32\n\
         [Peer]\nPublicKey = {KEY_C}\nAllowedIPs = 10.44.0.0/24\n"
    );
    connect_held(dir, &profile)
}

/// Connects `profile`. Every bind gets a clone of the held socket. Only the first connect may leave the port open: a
/// later bind must ask for the port the order persisted, as the real one would get another port without it.
fn connect_held(dir: &Path, profile: &str) -> LanFixture {
    let held = bind_loopback(None).unwrap();
    let held_port = held.local_addr().unwrap().port();
    let socket = held.try_clone().unwrap();
    let connected = std::sync::atomic::AtomicBool::new(false);
    let (base, ends) = mock_manager(dir, Arc::default());
    let backend = Backend {
        bind_socket: Arc::new(move |port| {
            let first = !connected.swap(true, Ordering::SeqCst);
            assert!(
                port == Some(held_port) || (first && port.is_none()),
                "asked for UDP port {port:?} (first bind: {first}), the fixture holds {held_port}"
            );
            socket
                .try_clone()
                .map_err(|e| format!("clone the held UDP socket: {e}"))
        }),
        ..base.backend.clone()
    };
    let wg = WireGuardManager::with_backend(dir, backend);
    wg.import("home", None, profile).unwrap();
    wg.connect("home").unwrap();
    LanFixture { wg, ends, held }
}

fn controller(
    wg: &WireGuardManager,
    changed: Arc<Notify>,
    stop: &CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(
        wg.clone()
            .run_lan_controller(mpsc::channel(1).1, changed, stop.clone()),
    )
}

/// Restarts one of two live managers under continuous traffic, on the real clock. The `lan_restart_by_hand_` tests prove
/// the same steps in order without one.
async fn restart_pair(restart: usize) {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let keys = [KEY_A, KEY_B];
    let hosts = [6, 10];
    let pair = [0, 1].map(|i| lan_manager(dirs[i].path(), keys[i], hosts[i]));
    let ports = pair
        .each_ref()
        .map(|side| side.wg.current_handle().unwrap().rebind_port(None).unwrap());
    for (i, LanFixture { wg, .. }) in pair.iter().enumerate() {
        let other = 1 - i;
        wg.apply_lan_peers_order(&WireGuardLanPeers {
            lan_ip: Some("192.168.1.180".parse().unwrap()),
            listen_port: Some(ports[i]),
            lan_peers: vec![loopback_peer(
                public_of(keys[other]),
                ports[other],
                hosts[other],
            )],
        })
        .unwrap();
    }
    let survivor = 1 - restart;
    let LanFixture { wg, ends, .. } = &pair[restart];
    let LanFixture {
        wg: other,
        ends: other_ends,
        ..
    } = &pair[survivor];
    let stop = CancellationToken::new();
    let old_stop = stop.child_token();
    let old_controller = controller(wg, Arc::default(), &old_stop);
    let survivor_controller = controller(other, Arc::default(), &stop);
    let (old_tx, mut old_rx) = ends.lock().unwrap().pop().unwrap();
    let (tx, mut rx) = other_ends.lock().unwrap().pop().unwrap();
    let from = [10, 44, 0, hosts[survivor]];
    let to = [10, 44, 0, hosts[restart]];
    let stream = ipv4_packet(from, to, b"continuous");
    let sender = tokio::spawn({
        let stream = stream.clone();
        async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tick.tick().await;
                if tx.send(stream.clone()).await.is_err() {
                    return;
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        assert_eq!(old_rx.recv().await.unwrap()[4..], stream);
        let before = ipv4_packet(to, from, b"before");
        old_tx.send(before.clone()).await.unwrap();
        assert_eq!(rx.recv().await.unwrap()[4..], before);
    })
    .await
    .expect("initial direct traffic both ways");
    // The stream goes on, and an engine whose device is full never stops.
    drop(old_rx);

    // Stop the controller and engine, leaving only the persisted profile and
    // order for restore. The survivor keeps sending on its original session.
    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), async {
        old_stop.cancel();
        old_controller.await.unwrap();
        let wg = wg.clone();
        let restore = tokio::task::spawn_blocking(move || {
            wg.shutdown();
            wg.begin_restore().unwrap().run();
            wg
        })
        .await
        .unwrap();
        let task = controller(&restore, Arc::default(), &stop);
        let (new_tx, mut new_rx) = ends.lock().unwrap().pop().unwrap();
        let after = ipv4_packet(to, from, b"after");
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        let outbound = async {
            loop {
                tokio::select! {
                    _ = tick.tick() => new_tx.send(after.clone()).await.unwrap(),
                    packet = rx.recv() => {
                        assert_eq!(packet.unwrap()[4..], after);
                        break;
                    }
                }
            }
        };
        let (packet, ()) = tokio::join!(new_rx.recv(), outbound);
        assert_eq!(packet.unwrap()[4..], stream);
        assert!(started.elapsed() < Duration::from_secs(2));
        stop.cancel();
        task.await.unwrap();
    })
    .await
    .expect("both directions recovered within two seconds of shutdown");
    sender.abort();
    drop(rx);
    survivor_controller.await.unwrap();
    wg.shutdown();
    other.shutdown();
}

#[tokio::test]
#[ignore = "wall-clock: recovery within two seconds of shutdown"]
async fn lan_restart_restarted_side_recovers() {
    restart_pair(0).await;
}

#[tokio::test]
#[ignore = "wall-clock: recovery within two seconds of shutdown"]
async fn lan_restart_survivor_side_recovers() {
    restart_pair(1).await;
}

/// Sent from the engine's own socket, so it reaches the peer after everything the engine sent before it.
pub(super) const MARKER: &[u8] = b"marker";

/// The other Mac of a restart test (`10.44.0.10`, [`KEY_B`]), moved by hand: it has no timers, controller or task, so
/// the test decides when each datagram is read and answered.
struct HandPeer {
    tunn: Tunn,
    udp: tokio::net::UdpSocket,
    /// A clone of the socket the fixture holds, and its address.
    engine_udp: std::net::UdpSocket,
    engine: SocketAddr,
}

impl HandPeer {
    async fn new(fixture: &LanFixture) -> Self {
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        Self::on(udp, fixture)
    }

    fn on(udp: tokio::net::UdpSocket, fixture: &LanFixture) -> Self {
        let engine_udp = fixture.socket();
        let port = engine_udp.local_addr().unwrap().port();
        Self {
            tunn: Self::session(),
            udp,
            engine_udp,
            engine: SocketAddr::from(([127, 0, 0, 1], port)),
        }
    }

    fn session() -> Tunn {
        let engine_key = PublicKey::from(&secret_of(KEY_A));
        Tunn::new(secret_of(KEY_B), engine_key, None, None, 0, None)
    }

    fn order(&self) -> WireGuardLanPeers {
        let port = self.udp.local_addr().unwrap().port();
        WireGuardLanPeers {
            listen_port: Some(self.engine.port()),
            lan_peers: vec![loopback_peer(public_of(KEY_B), port, 10)],
            ..Default::default()
        }
    }

    async fn receive(&self) -> Vec<u8> {
        let mut buf = vec![0; 2048];
        let (len, from) = self.udp.recv_from(&mut buf).await.unwrap();
        assert_eq!(from, self.engine, "the engine sends from the held port");
        buf.truncate(len);
        buf
    }

    /// Every datagram the engine sent before this call and the peer has not read.
    async fn sent_by_engine(&self) -> Vec<Vec<u8>> {
        let ip = std::net::Ipv4Addr::LOCALHOST;
        let port = self.udp.local_addr().unwrap().port();
        let to = if self.engine_udp.local_addr().unwrap().is_ipv6() {
            SocketAddr::from((ip.to_ipv6_mapped(), port))
        } else {
            SocketAddr::from((ip, port))
        };
        self.engine_udp.send_to(MARKER, to).unwrap();
        let mut sent = Vec::new();
        loop {
            let datagram = self.receive().await;
            if datagram == MARKER {
                return sent;
            }
            sent.push(datagram);
        }
    }

    /// Takes one datagram into the session, sends the session's answer, and returns the packet it carried.
    async fn accept(&mut self, datagram: &[u8]) -> Option<Vec<u8>> {
        let mut out = vec![0; 2048];
        match self.tunn.decapsulate(None, datagram, &mut out) {
            TunnResult::WriteToTunnelV4(packet, _) => Some(packet.to_vec()),
            TunnResult::WriteToNetwork(answer) => {
                self.udp.send_to(answer, self.engine).await.unwrap();
                None
            }
            // An error is a late datagram of a session that a restart dropped.
            _ => None,
        }
    }

    async fn send(&mut self, packet: &[u8]) {
        let mut out = vec![0; 2048];
        let TunnResult::WriteToNetwork(datagram) = self.tunn.encapsulate(packet, &mut out) else {
            panic!("expected an encrypted packet");
        };
        self.udp.send_to(datagram, self.engine).await.unwrap();
    }

    /// Answers the handshake the engine has already sent, and returns once the engine's first data has arrived.
    async fn answer_handshake(&mut self) {
        let sent = self.sent_by_engine().await;
        assert!(
            matches!(
                sent.first().map(|d| Tunn::parse_incoming_packet(d)),
                Some(Ok(Packet::HandshakeInit(_)))
            ),
            "the engine has already sent its handshake"
        );
        for datagram in &sent {
            assert_eq!(self.accept(datagram).await, None);
        }
        loop {
            let datagram = self.receive().await;
            assert_eq!(self.accept(&datagram).await, None);
            if matches!(
                Tunn::parse_incoming_packet(&datagram),
                Ok(Packet::PacketData(_))
            ) {
                break;
            }
        }
    }

    /// Answers the probe `wg` has just started, and promotes the peer on its confirmation.
    async fn answer_probe(&mut self, wg: &WireGuardManager) {
        self.answer_handshake().await;
        // The engine takes the response, answers with data and signals the confirmation in one step. It reads the
        // snapshot request, sent after that answer arrived, only when the step is over.
        let handle = wg.current_handle().unwrap();
        let live = || handle.snapshot().unwrap().live_lan_peers.remove(0);
        assert!(live().last_handshake_monotonic.is_some());
        assert_eq!(live().promoted_ip, None);
        assert_eq!(
            wg.active.probe_confirmed.notified().now_or_never(),
            Some(()),
            "an answered probe is confirmed at once"
        );
        wg.run_lan_phase(LanPhase::Confirm).unwrap();
        assert_eq!(live().promoted_ip, Some("10.44.0.10".parse().unwrap()));
    }

    /// Carries `payload` to the engine's device and back. Only a route to this peer delivers either packet.
    async fn exchange(
        &mut self,
        device: &mut (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Vec<u8>>),
        payload: &[u8],
    ) {
        let inbound = ipv4_packet([10, 44, 0, 10], [10, 44, 0, 6], payload);
        self.send(&inbound).await;
        assert_eq!(device.1.recv().await.unwrap()[4..], inbound);
        let outbound = ipv4_packet([10, 44, 0, 6], [10, 44, 0, 10], payload);
        device.0.send(outbound.clone()).await.unwrap();
        let received = loop {
            let datagram = self.receive().await;
            if let Some(packet) = self.accept(&datagram).await {
                break packet;
            }
        };
        assert_eq!(received, outbound);
    }
}

/// Ends a test whose engine never sends what the test waits for. Nothing in the test is timed against it.
pub(super) async fn or_hung<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), test)
        .await
        .expect("the engine never sent what the test waits for")
}

fn assert_probe_requested(wg: &WireGuardManager) {
    assert_eq!(
        wg.active.tunnel_up.notified().now_or_never(),
        Some(()),
        "a tunnel that comes up asks the controller for a probe at once"
    );
}

#[tokio::test]
async fn lan_restart_by_hand_static_peer_handshakes_at_start() {
    or_hung(async {
        let dir = tempfile::tempdir().unwrap();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let profile = format!(
            "[Interface]\nPrivateKey = {KEY_A}\nAddress = 10.44.0.6/32\n\
             [Peer]\nPublicKey = {}\nAllowedIPs = 10.44.0.0/24\nEndpoint = {}\nPersistentKeepalive = 25\n",
            public_of(KEY_B),
            udp.local_addr().unwrap()
        );
        let fixture = connect_held(dir.path(), &profile);
        let mut peer = HandPeer::on(udp, &fixture);
        let LanFixture { wg, ends, .. } = fixture;
        // The engine contacts its static peers before it takes its first command.
        wg.current_handle().unwrap().snapshot().unwrap();
        peer.answer_handshake().await;
        let mut device = ends.lock().unwrap().pop().unwrap();
        peer.exchange(&mut device, b"static").await;
        wg.shutdown();
    })
    .await;
}

#[tokio::test]
async fn lan_restart_by_hand_restarted_side_probes_confirms_and_recovers() {
    or_hung(async {
        let dir = tempfile::tempdir().unwrap();
        let fixture = lan_manager(dir.path(), KEY_A, 6);
        let mut peer = HandPeer::new(&fixture).await;
        let LanFixture { wg, ends, .. } = fixture;
        assert_probe_requested(&wg);
        wg.apply_lan_peers_order(&peer.order()).unwrap();
        peer.answer_probe(&wg).await;
        let mut device = ends.lock().unwrap().pop().unwrap();
        peer.exchange(&mut device, b"before").await;

        wg.shutdown();
        peer.sent_by_engine().await;
        // The survivor still sends on its original session. The restored engine must drop this.
        let stale = ipv4_packet([10, 44, 0, 10], [10, 44, 0, 6], b"stale");
        peer.send(&stale).await;

        // Only the persisted profile and order are left to restore from.
        wg.begin_restore().unwrap().run();
        assert_probe_requested(&wg);
        let probe = wg.run_lan_phase(LanPhase::Probe).unwrap();
        assert_eq!(probe.outcome, ProbeOutcome::NeedsSettle);
        peer.answer_probe(&wg).await;
        let mut device = ends.lock().unwrap().pop().unwrap();
        peer.exchange(&mut device, b"after").await;
        wg.shutdown();
    })
    .await;
}

#[tokio::test]
async fn lan_restart_by_hand_survivor_side_answers_and_recovers() {
    or_hung(async {
        let dir = tempfile::tempdir().unwrap();
        let fixture = lan_manager(dir.path(), KEY_A, 6);
        let mut peer = HandPeer::new(&fixture).await;
        let LanFixture { wg, ends, .. } = fixture;
        wg.apply_lan_peers_order(&peer.order()).unwrap();
        peer.answer_probe(&wg).await;
        let mut device = ends.lock().unwrap().pop().unwrap();
        peer.exchange(&mut device, b"before").await;

        // The peer comes back with its key and port, and no session.
        peer.tunn = HandPeer::session();
        let mut out = vec![0; 2048];
        let TunnResult::WriteToNetwork(init) =
            peer.tunn.format_handshake_initiation(&mut out, false)
        else {
            panic!("expected a handshake initiation");
        };
        peer.udp.send_to(init, peer.engine).await.unwrap();
        loop {
            let datagram = peer.receive().await;
            assert_eq!(peer.accept(&datagram).await, None);
            if matches!(
                Tunn::parse_incoming_packet(&datagram),
                Ok(Packet::HandshakeResponse(_))
            ) {
                break;
            }
        }
        // The survivor kept the direct path: no probe or promotion runs before the exchange.
        peer.exchange(&mut device, b"after").await;
        wg.shutdown();
    })
    .await;
}

#[tokio::test]
async fn lan_restart_unanswered_probe_keeps_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let LanFixture {
        wg, ends: _ends, ..
    } = lan_manager(dir.path(), KEY_A, 6);
    let handle = wg.current_handle().unwrap();
    let first = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    // An earlier silent probe forces a real deadline pass while the later
    // unanswered peer must still be probing.
    let mut order = WireGuardLanPeers {
        lan_peers: vec![
            loopback_peer(public_of(KEY_B), first.local_addr().unwrap().port(), 10),
            loopback_peer(public_of(KEY_C), second.local_addr().unwrap().port(), 11),
            loopback_peer(KEY_A.into(), port, 12),
        ],
        ..Default::default()
    };
    wg.apply_lan_peers_order(&order).unwrap();
    let changed = Arc::new(Notify::new());
    let stop = CancellationToken::new();
    let task = controller(&wg, Arc::clone(&changed), &stop);
    tokio::time::sleep(Duration::from_secs(1)).await;
    order.lan_peers.push(loopback_peer(KEY_B.into(), port, 13));
    let installed = Instant::now();
    wg.apply_lan_peers_order(&order).unwrap();
    wg.tunnel_up_notify().notify_one();
    let key = lan_peers::decode_public_key(KEY_B).unwrap();
    let probe = || {
        handle
            .snapshot()
            .unwrap()
            .live_lan_peers
            .into_iter()
            .find(|p| p.public_key == key)
    };
    let pending = probe().unwrap();
    assert_eq!(pending.promoted_ip, None);
    let pin = handle.lan_routes.lock().unwrap().probing_routes[KEY_B].clone();
    // Leave enough separation to detect a deadline restarted at confirmation.
    tokio::time::sleep(Duration::from_secs(1)).await;
    for (count, (socket, secret)) in [(&first, KEY_B), (&second, KEY_C)].into_iter().enumerate() {
        engine::tests::answer_lan_probe(socket, secret).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.lan_routes.lock().unwrap().recorded_routes.len() != count + 1 {
                changed.notified().await;
            }
        })
        .await
        .expect("each answer promoted immediately");
        assert_eq!(probe().as_ref(), Some(&pending));
        let routes = handle.lan_routes.lock().unwrap();
        assert_eq!(routes.probing_routes[KEY_B], pin);
        assert!(routes.probing_routes.contains_key(KEY_A));
        assert_eq!(routes.recorded_routes[&public_of(secret)], pin);
    }

    let deadline = installed + LAN_PROBE_DEADLINE;
    tokio::time::timeout_at(deadline.into(), async {
        while handle
            .lan_routes
            .lock()
            .unwrap()
            .probing_routes
            .contains_key(KEY_A)
        {
            changed.notified().await;
        }
    })
    .await
    .expect("earlier silent probe expired first");
    assert_eq!(probe().as_ref(), Some(&pending));
    assert_eq!(handle.lan_routes.lock().unwrap().probing_routes[KEY_B], pin);
    tokio::time::timeout_at((deadline + Duration::from_millis(750)).into(), async {
        while probe().is_some() {
            changed.notified().await;
        }
    })
    .await
    .expect("later probe expired at its original deadline");
    assert!(Instant::now() >= deadline);
    let live = handle.snapshot().unwrap().live_lan_peers;
    assert_eq!(live.len(), 2);
    assert!(live.iter().all(|peer| peer.promoted_ip.is_some()));
    assert!(handle.lan_routes.lock().unwrap().probing_routes.is_empty());
    stop.cancel();
    task.await.unwrap();
    wg.shutdown();
}
