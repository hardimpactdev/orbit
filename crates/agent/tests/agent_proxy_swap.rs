//! Isolated Linux integration proof for the agent upgrade swap with a real `orbit-agent proxy`
//! process: verifies real `current` symlink flips, real `/proc/<pid>/exe` inspection, real TCP
//! listener and HTTP proxy readiness, version pruning, and rollback on proxy failure without
//! touching host systemd units or host networking.
#![cfg(target_os = "linux")]

use rustix::process::{Pid, Signal, kill_process};
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_agent_tools::agent_install::{
    Health, ProxyHandover, runtime,
    swap::{self, Host, ManagedProxy, Plan},
};
use orbit_proto::InstallOutcome;
use uuid::Uuid;

const PROXY_UNIT: &str = "orbit-proxy.service";
const AGENT_UNIT: &str = "orbit-agent.service";

/// Isolated host running a real `<root>/current/bin/orbit-agent proxy` child process on loopback
/// alongside an in-process simulated agent unit, backed by real `/proc/<pid>/exe` reads and real
/// TCP readiness probes.
struct RealProxyHost {
    plan: Plan,
    listen: SocketAddr,
    services: SocketAddr,
    proxy_child: Option<Child>,
    _owner_marker: fs::File,
    notify: UnixDatagram,
    successor: Option<u32>,
    previous_proxy: Option<ProxyHandover>,
    stall_after_promotion: bool,
    stalled_pid: Option<u32>,
    restored_probes: usize,
    parent: TcpListener,
    agent_pid: u32,
    agent_running: Option<String>,
    agent_good: Vec<String>,
    start: Instant,
    elapsed: Duration,
}

impl RealProxyHost {
    fn new(plan: Plan, listen: SocketAddr, agent_good: &[&str]) -> Self {
        // The simulated agent keeps a current inventory across proxy handovers.
        fs::write(
            plan.state.join("owners.json"),
            r#"{"revision":1,"owners":{"127.0.0.1":7,"127.0.0.2":8,"127.0.0.3":9,"127.0.0.4":10},"sccache_peers":{"127.0.0.2":"unrestricted","127.0.0.4":"restricted"}}"#,
        )
        .unwrap();
        let marker = plan.state.join("owners.revision");
        fs::write(&marker, "1").unwrap();
        let owner_marker = fs::File::open(marker).unwrap();
        owner_marker.try_lock().unwrap();
        let notify = UnixDatagram::bind(plan.state.join("notify")).unwrap();
        notify
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        Self {
            notify,
            successor: None,
            previous_proxy: None,
            stall_after_promotion: false,
            stalled_pid: None,
            restored_probes: 0,
            parent: TcpListener::bind("127.0.0.1:0").unwrap(),
            agent_running: Some(plan.previous.clone()),
            plan,
            listen,
            services: free_loopback_addr(),
            proxy_child: None,
            _owner_marker: owner_marker,
            agent_pid: 1000,
            agent_good: agent_good.iter().map(|v| (*v).to_owned()).collect(),
            start: Instant::now(),
            elapsed: Duration::ZERO,
        }
    }

    fn receive_pid(&self) -> Option<u32> {
        let mut bytes = [0; 512];
        let count = self.notify.recv(&mut bytes).ok()?;
        std::str::from_utf8(&bytes[..count])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("MAINPID=")?.parse().ok())
    }

    fn acknowledge_barrier(&self) {
        // recv drops the accompanying file descriptor, just like systemd.
        let mut bytes = [0; 512];
        let count = self.notify.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"BARRIER=1");
    }

    fn stop_proxy(&mut self) {
        if let Some(pid) = self.successor.take() {
            let _ = kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::KILL);
        }
        if let Some(mut child) = self.proxy_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn spawn_proxy(&mut self) -> bool {
        self.stop_proxy();
        let current_bin = self.plan.root.join("current").join(runtime::AGENT);
        let Ok(child) = Command::new(&current_bin)
            .args([
                "proxy",
                "--listen",
                &self.listen.to_string(),
                "--cidr",
                "127.0.0.0/8",
            ])
            .env("NOTIFY_SOCKET", self.plan.state.join("notify"))
            .env("ORBIT_PROXY_OWNER_DIR", &self.plan.state)
            .env(
                "UPSTREAM_PROXY",
                format!("http://{}", self.parent.local_addr().unwrap()),
            )
            .env("ORBIT_PROXY_SERVICES", self.services.to_string())
            .env("ORBIT_PROXY_SCCACHE_DIR", self.plan.state.join("sccache"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        self.proxy_child = Some(child);
        true
    }

    fn proxy_alive_pid(&mut self) -> Option<u32> {
        if let Some(pid) = self.successor {
            return Path::new(&format!("/proc/{pid}/exe"))
                .exists()
                .then_some(pid);
        }
        let child = self.proxy_child.as_mut()?;
        match child.try_wait() {
            Ok(None) => Some(child.id()),
            _ => None,
        }
    }

    fn wait_initial_proxy_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(pid) = self.proxy_alive_pid()
                && swap::services_ready(self.services, pid)
                && TcpStream::connect_timeout(&self.listen, Duration::from_millis(200)).is_ok()
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!(
            "initial real orbit-agent proxy did not listen on {}",
            self.listen
        );
    }
}

impl Drop for RealProxyHost {
    fn drop(&mut self) {
        self.stop_proxy();
    }
}

impl Host for RealProxyHost {
    fn restart(&mut self, unit: &str) -> bool {
        if unit == PROXY_UNIT {
            panic!("running managed proxies must be reloaded");
        }
        assert_eq!(unit, AGENT_UNIT);
        let current = runtime::current(&self.plan.root)
            .expect("read current link")
            .expect("current link exists");
        self.agent_pid += 1;
        self.agent_running = self.agent_good.contains(&current).then_some(current);
        true
    }

    fn replace_proxy(&mut self, unit: &str) -> bool {
        assert_eq!(unit, PROXY_UNIT);
        assert!(self.stalled_pid.is_none(), "rollback cannot rely on HUP");
        let old = self.proxy_alive_pid().unwrap();
        self.previous_proxy = Some(ProxyHandover::open(old).unwrap());
        kill_process(Pid::from_raw(old as i32).unwrap(), Signal::HUP).unwrap();
        self.successor = self.receive_pid();
        if self.successor.is_none() {
            return false;
        }
        self.acknowledge_barrier();
        true
    }

    fn commit_proxy(&mut self, unit: &str) {
        assert_eq!(unit, PROXY_UNIT);
        self.previous_proxy.take().unwrap().commit().unwrap();
    }

    fn resume_proxy(&mut self, unit: &str) -> Option<u32> {
        assert_eq!(unit, PROXY_UNIT);
        let old = self.proxy_child.as_ref().unwrap().id();
        self.previous_proxy.take().unwrap().resume().unwrap();
        assert_eq!(self.receive_pid(), Some(old));
        self.acknowledge_barrier();
        self.successor = None;
        Some(old)
    }

    fn main_pid(&mut self, unit: &str) -> Option<u32> {
        if unit == PROXY_UNIT {
            return self.proxy_alive_pid();
        }
        Some(self.agent_pid)
    }

    fn active(&mut self, unit: &str) -> bool {
        if unit == PROXY_UNIT {
            return self.proxy_alive_pid().is_some();
        }
        self.agent_running.is_some()
    }

    fn exe(&mut self, pid: u32) -> Option<PathBuf> {
        if self.proxy_alive_pid() == Some(pid) {
            return fs::read_link(format!("/proc/{pid}/exe")).ok();
        }
        self.agent_running
            .as_deref()
            .map(|ver| runtime::agent(&self.plan.root, ver))
    }

    fn health(&mut self) -> Option<Health> {
        self.agent_running.clone().map(|version| Health {
            pid: self.agent_pid,
            runtime_version: Some(version),
            sent_at: Utc::now(),
            sha256: None,
            exe: None,
        })
    }

    fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
        let mut exes = Vec::new();
        if let Some(pid) = self.proxy_alive_pid()
            && let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe"))
        {
            exes.push(exe);
        }
        Ok(exes)
    }

    fn managed_proxy(&mut self, root: &Path) -> Option<ManagedProxy> {
        let pid = self.proxy_alive_pid()?;
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let expected = root.join("current").join(runtime::AGENT);
        if cmdline.split(|&byte| byte == 0).next()? != expected.as_os_str().as_encoded_bytes() {
            return None;
        }
        let previous_version = runtime::version_for_root(root, &exe);
        Some(ManagedProxy {
            unit: PROXY_UNIT.into(),
            listen_addr: self.listen,
            previous_version,
        })
    }

    fn tcp_ready(&mut self, addr: SocketAddr) -> bool {
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
    }

    fn services_ready(&mut self, addr: SocketAddr, pid: u32) -> bool {
        assert_eq!(addr, swap::services_addr(self.listen));
        let ready = swap::services_ready(self.services, pid);
        if ready && self.stall_after_promotion && self.successor == Some(pid) {
            // The PID has changed and the external services probe succeeded.
            // Simulate a stall during the updater's stability window.
            self.stall_after_promotion = false;
            self.stalled_pid = Some(pid);
            kill_process(Pid::from_raw(pid as i32).unwrap(), Signal::STOP).unwrap();
        }
        if ready && self.stalled_pid.is_some() && self.successor.is_none() {
            assert_eq!(self.proxy_child.as_ref().unwrap().id(), pid);
            self.restored_probes += 1;
        }
        ready
    }

    fn now(&self) -> Instant {
        self.start + self.elapsed
    }

    fn sleep(&mut self, duration: Duration) {
        // Give the real proxy child process real time to bind/settle while keeping the test fast.
        std::thread::sleep(Duration::from_millis(25));
        self.elapsed += duration;
    }
}

fn free_loopback_addr() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    listener.local_addr().expect("read local addr")
}

fn install_binary(root: &Path, version: &str, source_bin: &Path) {
    let staged = root.join(format!(".{version}.copy"));
    fs::copy(source_bin, &staged).expect("copy binary into staging file");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    runtime::build(root, version, &staged, &[]).expect("build version folder");
}

/// Read through EOF and check the full body, since a connection may be
/// reset after connect() or truncated after receiving the response headers.
fn exchange(addr: SocketAddr, request: &[u8], status: &str) -> String {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream.write_all(request).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with(status), "{response:?}");
    let length = headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().unwrap())
    });
    assert_eq!(length, Some(body.len()));
    body.to_owned()
}

fn assert_proxy_serves_http(addr: SocketAddr) {
    let body = exchange(
        addr,
        b"GET http://blocked.orbit/ HTTP/1.1\r\nHost: blocked.orbit\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 403 ",
    );
    assert_eq!(body, "forbidden");
}

fn assert_services_respond(addr: SocketAddr) {
    let body = exchange(
        addr,
        b"GET /_orbit/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        "HTTP/1.1 200 ",
    );
    body.strip_prefix("orbit-proxy ")
        .unwrap()
        .parse::<u32>()
        .unwrap();
}

/// A connection to the compiler cache from the guest address `peer`. The door's own address may only probe readiness.
fn cache_request(door: SocketAddr, peer: &str, request: &[u8]) -> TcpStream {
    let connect = async {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind(format!("{peer}:0").parse().unwrap())?;
        socket.connect(door).await?.into_std()
    };
    let mut stream = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(connect)
        .unwrap();
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request).unwrap();
    stream
}

fn cache_answer(mut stream: TcpStream) -> String {
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

fn begin_download(host: &RealProxyHost) -> (TcpStream, TcpStream) {
    let mut download = TcpStream::connect(host.listen).unwrap();
    download
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    download.write_all(b"GET http://example.org/package HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n").unwrap();
    host.parent.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut upstream = loop {
        match host.parent.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("waiting for the upstream request: {e}"),
        }
    };
    upstream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = [0; 1024];
    assert!(upstream.read(&mut bytes).unwrap() > 0);
    upstream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfirst")
        .unwrap();
    let mut response = Vec::new();
    while !response.ends_with(b"first") {
        let n = download.read(&mut bytes).unwrap();
        assert!(n > 0);
        response.extend_from_slice(&bytes[..n]);
    }

    (download, upstream)
}

fn running_proxy() -> (tempfile::TempDir, RealProxyHost, Plan) {
    let agent_bin = Path::new(env!("CARGO_BIN_EXE_orbit-agent"));
    let dir = tempfile::tempdir().expect("create tempdir");
    let root = dir.path().join("agent");
    let state = dir.path().join("state");
    fs::create_dir_all(&root).expect("create root");
    fs::create_dir_all(&state).expect("create state");

    for version in ["v0", "v1", "v2"] {
        install_binary(&root, version, agent_bin);
    }
    runtime::flip(&root, "v1").expect("flip to v1");

    let listen = free_loopback_addr();
    let plan = Plan {
        id: Uuid::new_v4(),
        root: root.clone(),
        version: "v2".into(),
        previous: "v1".into(),
        unit: AGENT_UNIT.into(),
        state,
        target_mode: runtime::ActivationMode::Versioned,
        previous_mode: runtime::ActivationMode::Versioned,
        target_binary_sha256: None,
        previous_binary_sha256: None,
        recovery_version: None,
    };

    let mut host = RealProxyHost::new(plan.clone(), listen, &["v1", "v2"]);
    assert!(host.spawn_proxy(), "start initial v1 proxy");
    host.wait_initial_proxy_ready();
    (dir, host, plan)
}

fn assert_reaped(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Path::new(&format!("/proc/{pid}")).exists() {
        assert!(Instant::now() < deadline, "proxy {pid} was not reaped");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn crash_during_download(another_reload: bool) {
    let (_dir, mut host, plan) = running_proxy();
    let original = host.proxy_alive_pid().unwrap();
    let (mut download, mut upstream) = begin_download(&host);
    assert_eq!(
        swap::run(&plan, &mut host).unwrap().outcome,
        InstallOutcome::Installed
    );
    if another_reload {
        // The intermediate generation has no active download and can exit
        // before the original parent. Its successor must remain supervised.
        let intermediate = host.successor.unwrap();
        assert!(host.replace_proxy(PROXY_UNIT));
        host.commit_proxy(PROXY_UNIT);
        assert_reaped(intermediate);
    }
    let promoted = host.successor.take().unwrap();
    assert!(swap::services_ready(host.services, promoted));
    kill_process(Pid::from_raw(promoted as i32).unwrap(), Signal::KILL).unwrap();
    host.successor = host.receive_pid();
    let recovered = host
        .successor
        .expect("no new MAINPID while download was open");
    host.acknowledge_barrier();
    assert_reaped(promoted);
    assert_ne!(recovered, original);
    assert_ne!(recovered, promoted);
    assert_eq!(host.exe(recovered), Some(runtime::agent(&plan.root, "v2")));
    assert_proxy_serves_http(host.listen);
    assert!(swap::services_ready(host.services, recovered));
    let old = host.proxy_child.as_mut().unwrap();
    assert!(old.try_wait().unwrap().is_none());
    upstream.write_all(b"last").unwrap();
    let mut remainder = String::new();
    download.read_to_string(&mut remainder).unwrap();
    assert_eq!(remainder, "last");
    assert!(old.wait().unwrap().success());
    assert!(swap::services_ready(host.services, recovered));
}

#[test]
#[ignore = "kills the committed proxy during a real download"]
fn proxy_merge_committed_main_exit_recovers_both_doors_before_download_finishes() {
    crash_during_download(false);
}

#[test]
#[ignore = "kills a promoted grandchild during the original proxy drain"]
fn proxy_merge_supervises_a_later_main_after_intermediate_drain_finishes() {
    crash_during_download(true);
}

#[test]
#[ignore = "pauses the promoted proxy during the health window"]
fn proxy_merge_stalled_main_rolls_back_without_dropping_the_original_download() {
    let (_dir, mut host, plan) = running_proxy();
    let original = host.proxy_alive_pid().unwrap();
    let (mut download, mut upstream) = begin_download(&host);
    host.stall_after_promotion = true;
    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack, "{record:?}");
    let stalled = host
        .stalled_pid
        .expect("candidate reached external readiness");
    assert_ne!(stalled, original);
    assert_eq!(host.proxy_alive_pid(), Some(original));
    assert_eq!(host.exe(original), Some(runtime::agent(&plan.root, "v1")));
    assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
    assert!(host.restored_probes > 1, "verify rollback stability");
    assert_proxy_serves_http(host.listen);
    assert!(swap::services_ready(host.services, original));
    upstream.write_all(b"last").unwrap();
    let mut remainder = String::new();
    download.read_to_string(&mut remainder).unwrap();
    assert_eq!(remainder, "last");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Path::new(&format!("/proc/{stalled}/exe")).exists() {
        assert!(Instant::now() < deadline, "rejected main still running");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "starts real proxy processes and stalls a systemd barrier"]
fn proxy_merge_failed_converge_drains_candidate_then_updates() {
    use rustix::net::{RecvAncillaryBuffer, RecvFlags, recvmsg};
    use std::io::IoSliceMut;
    use std::mem::MaybeUninit;

    let (_dir, mut host, mut plan) = running_proxy();
    let original = host.proxy_alive_pid().unwrap();
    let pid = Pid::from_raw(original as i32).unwrap();
    runtime::flip(&plan.root, "v2").unwrap();
    kill_process(pid, Signal::HUP).unwrap();
    let candidate = host.receive_pid().unwrap();
    assert_ne!(candidate, original);
    // Keep the barrier FD open until the promotion times out. Pause just
    // the parent while connecting, so the stream must belong to the child.
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut barrier = RecvAncillaryBuffer::new(&mut space);
    let mut bytes = [0; 64];
    let msg = recvmsg(
        &host.notify,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut barrier,
        RecvFlags::empty(),
    )
    .unwrap();
    assert_eq!(&bytes[..msg.bytes], b"BARRIER=1");
    kill_process(pid, Signal::STOP).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !fs::read_to_string(format!("/proc/{original}/status"))
        .unwrap()
        .contains("State:\tT")
    {
        assert!(Instant::now() < deadline, "parent did not stop");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (mut download, mut upstream) = begin_download(&host);
    kill_process(pid, Signal::CONT).unwrap();
    host.notify
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    assert_eq!(host.receive_pid(), Some(original));
    drop(barrier);
    let count = host.notify.recv(&mut bytes).unwrap();
    assert_eq!(&bytes[..count], b"BARRIER=1");
    // Wait for the child to release both inherited listeners. Only its
    // already accepted stream may remain by the time the final chunk arrives.
    let sockets = |pid| {
        fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter(|target| target.to_string_lossy().starts_with("socket:["))
            .collect::<std::collections::BTreeSet<_>>()
    };
    let original_sockets = sockets(original);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !original_sockets.is_disjoint(&sockets(candidate)) {
        assert!(Instant::now() < deadline, "candidate did not retire");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(swap::services_ready(host.services, original));
    upstream.write_all(b"last").unwrap();
    let mut remainder = String::new();
    download.read_to_string(&mut remainder).unwrap();
    assert_eq!(remainder, "last");

    // The failed converge left the agent on v2 and the proxy on v1.
    // The next updater must still find it, move it to v3 and probe both ports.
    install_binary(
        &plan.root,
        "v3",
        Path::new(env!("CARGO_BIN_EXE_orbit-agent")),
    );
    plan.previous = "v2".into();
    plan.version = "v3".into();
    host.agent_running = Some("v2".into());
    host.agent_good.push("v3".into());
    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::Installed, "{record:?}");
    let next = host.proxy_alive_pid().unwrap();
    assert_ne!(next, original);
    assert_eq!(host.exe(next), Some(runtime::agent(&plan.root, "v3")));
    assert!(swap::services_ready(host.services, next));
    assert_proxy_serves_http(host.listen);
}

#[test]
#[ignore = "starts real proxy processes on loopback and uses wall-clock time"]
fn real_proxy_follows_agent_upgrade_and_serves_on_new_binary() {
    let (_dir, mut host, plan) = running_proxy();
    let root = &plan.root;
    let listen = host.listen;
    let old_pid = host.proxy_alive_pid().unwrap();
    let old_exe = fs::read_link(format!("/proc/{old_pid}/exe")).expect("read v1 proxy exe");
    assert_eq!(
        runtime::version_for_root(root, &old_exe).as_deref(),
        Some("v1")
    );
    assert_proxy_serves_http(listen);

    let (mut download, mut upstream) = begin_download(&host);
    let services = host.services;
    let record = std::thread::scope(|scope| {
        let (finished, until) = tokio::sync::watch::channel(());
        for i in 0..16 {
            let until = until.clone();
            scope.spawn(move || {
                while until.has_changed().is_ok() {
                    if i % 2 == 0 {
                        assert_proxy_serves_http(listen);
                    } else {
                        assert_services_respond(services);
                    }
                }
            });
        }
        let result = swap::run(&plan, &mut host);
        drop(finished);
        result.unwrap()
    });
    assert_eq!(record.outcome, InstallOutcome::Installed, "{record:?}");
    assert_eq!(runtime::current(root).unwrap().as_deref(), Some("v2"));

    let new_pid = host.proxy_alive_pid().expect("v2 proxy alive");
    assert!(
        host.proxy_child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none()
    );
    upstream.write_all(b"last").unwrap();
    let mut remainder = String::new();
    download.read_to_string(&mut remainder).unwrap();
    assert_eq!(remainder, "last");
    assert!(host.proxy_child.as_mut().unwrap().wait().unwrap().success());
    assert_ne!(new_pid, old_pid, "proxy process must be replaced");
    let new_exe = fs::read_link(format!("/proc/{new_pid}/exe")).expect("read v2 proxy exe");
    assert_eq!(
        runtime::version_for_root(root, &new_exe).as_deref(),
        Some("v2"),
        "real /proc/<pid>/exe must resolve to upgraded v2 binary: {}",
        new_exe.display()
    );
    assert_proxy_serves_http(listen);
    assert!(!root.join("v0").exists(), "superseded v0 folder pruned");
    assert!(root.join("v1").is_dir(), "rollback target v1 preserved");
    assert!(root.join("v2").is_dir(), "active version v2 preserved");
}

/// An upload that began before a handover ends in the old proxy, while the new one serves the same folder.
#[test]
#[ignore = "starts real proxy processes on loopback and uses wall-clock time"]
fn compiler_cache_uploads_span_a_proxy_handover() {
    let (_dir, mut host, plan) = running_proxy();
    let door = host.services;
    let cache = plan.state.join("sccache");
    let request = |method: &str, key: &str, body: &str| {
        format!(
            "{method} /sccache/{key} HTTP/1.1\r\nHost: bridge\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let send = |peer: &str, method: &str, key: &str, body: &str| {
        cache_answer(cache_request(
            door,
            peer,
            request(method, key, body).as_bytes(),
        ))
    };
    let refused = send("127.0.0.3", "PUT", "a/entry", "x");
    assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
    let whole = request("PUT", "a/b/old", "first-last");
    let (begun, rest) = whole.split_at(whole.len() - 5);
    let mut upload = cache_request(door, "127.0.0.2", begun.as_bytes());
    let staging = cache.join(".tmp");
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_dir(&staging).map_or(0, Iterator::count) == 0 {
        assert!(Instant::now() < deadline, "the upload never began");
        std::thread::sleep(Duration::from_millis(10));
    }

    let old = host.proxy_alive_pid().unwrap();
    assert_eq!(
        swap::run(&plan, &mut host).unwrap().outcome,
        InstallOutcome::Installed
    );
    assert_ne!(host.proxy_alive_pid(), Some(old));
    assert!(
        host.proxy_child
            .as_mut()
            .unwrap()
            .try_wait()
            .unwrap()
            .is_none(),
        "the old proxy still has the upload"
    );
    let created = send("127.0.0.2", "PUT", "a/b/new", "second");
    assert!(created.starts_with("HTTP/1.1 201"), "{created}");
    upload.write_all(rest.as_bytes()).unwrap();
    let created = cache_answer(upload);
    assert!(created.starts_with("HTTP/1.1 201"), "{created}");
    assert!(host.proxy_child.as_mut().unwrap().wait().unwrap().success());
    for (key, body) in [("a/b/old", "first-last"), ("a/b/new", "second")] {
        let found = send("127.0.0.2", "GET", key, "");
        assert!(
            found.starts_with("HTTP/1.1 200") && found.ends_with(body),
            "{found}"
        );
    }
    // A task's container has the same keys in a bucket of its own, on the new proxy as on the old one.
    let missing = send("127.0.0.4", "GET", "a/b/old", "");
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let created = send("127.0.0.4", "PUT", "a/b/old", "task");
    assert!(created.starts_with("HTTP/1.1 201"), "{created}");
    for (peer, body) in [("127.0.0.2", "first-last"), ("127.0.0.4", "task")] {
        let found = send(peer, "GET", "a/b/old", "");
        assert!(
            found.starts_with("HTTP/1.1 200") && found.ends_with(body),
            "{found}"
        );
    }
    // Both processes and both buckets count into one limit: three entries of one block.
    assert_eq!(
        fs::read_to_string(cache.join(".quota.lock")).unwrap(),
        format!("{:020}", 3 * 4096)
    );
    assert_eq!(fs::read_dir(staging).unwrap().count(), 0);
}

#[test]
#[ignore = "starts real proxy processes on loopback and uses wall-clock time"]
fn real_proxy_failure_rolls_back_agent_and_restores_previous_proxy() {
    let agent_bin = Path::new(env!("CARGO_BIN_EXE_orbit-agent"));
    let false_bin = Path::new("/bin/false");
    let dir = tempfile::tempdir().expect("create tempdir");
    let root = dir.path().join("agent");
    let state = dir.path().join("state");
    fs::create_dir_all(&root).expect("create root");
    fs::create_dir_all(&state).expect("create state");

    install_binary(&root, "v0", agent_bin);
    install_binary(&root, "v1", agent_bin);
    install_binary(&root, "v2", false_bin);
    runtime::flip(&root, "v1").expect("flip to v1");

    let listen = free_loopback_addr();
    let plan = Plan {
        id: Uuid::new_v4(),
        root: root.clone(),
        version: "v2".into(),
        previous: "v1".into(),
        unit: AGENT_UNIT.into(),
        state,
        target_mode: runtime::ActivationMode::Versioned,
        previous_mode: runtime::ActivationMode::Versioned,
        target_binary_sha256: None,
        previous_binary_sha256: None,
        recovery_version: None,
    };

    let mut host = RealProxyHost::new(plan.clone(), listen, &["v1", "v2"]);
    assert!(host.spawn_proxy(), "start initial v1 proxy");
    host.wait_initial_proxy_ready();
    assert_proxy_serves_http(listen);

    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack, "{record:?}");
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_health_check_failed")
    );
    assert_eq!(runtime::current(&root).unwrap().as_deref(), Some("v1"));
    assert_eq!(host.agent_running.as_deref(), Some("v1"));

    let restored_pid = host.proxy_alive_pid().expect("rolled-back v1 proxy alive");
    let restored_exe =
        fs::read_link(format!("/proc/{restored_pid}/exe")).expect("read restored proxy exe");
    assert_eq!(
        runtime::version_for_root(&root, &restored_exe).as_deref(),
        Some("v1"),
        "real /proc/<pid>/exe must be restored to v1 binary: {}",
        restored_exe.display()
    );
    assert_proxy_serves_http(listen);
    assert!(root.join("v0").is_dir(), "rollback must not prune versions");
}

#[test]
#[ignore = "starts real proxy processes on loopback and uses wall-clock time"]
fn real_agent_failure_rolls_back_without_disrupting_live_proxy() {
    let agent_bin = Path::new(env!("CARGO_BIN_EXE_orbit-agent"));
    let dir = tempfile::tempdir().expect("create tempdir");
    let root = dir.path().join("agent");
    let state = dir.path().join("state");
    fs::create_dir_all(&root).expect("create root");
    fs::create_dir_all(&state).expect("create state");

    install_binary(&root, "v0", agent_bin);
    install_binary(&root, "v1", agent_bin);
    install_binary(&root, "v2", agent_bin);
    runtime::flip(&root, "v1").expect("flip to v1");

    let listen = free_loopback_addr();
    let plan = Plan {
        id: Uuid::new_v4(),
        root: root.clone(),
        version: "v2".into(),
        previous: "v1".into(),
        unit: AGENT_UNIT.into(),
        state,
        target_mode: runtime::ActivationMode::Versioned,
        previous_mode: runtime::ActivationMode::Versioned,
        target_binary_sha256: None,
        previous_binary_sha256: None,
        recovery_version: None,
    };

    // Only `v1` agent is healthy; `v2` agent fails its health check.
    let mut host = RealProxyHost::new(plan.clone(), listen, &["v1"]);
    assert!(host.spawn_proxy(), "start initial v1 proxy");
    host.wait_initial_proxy_ready();
    let original_pid = host.proxy_alive_pid().expect("v1 proxy alive");
    assert_proxy_serves_http(listen);

    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack, "{record:?}");
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_health_check_failed")
    );
    assert_eq!(runtime::current(&root).unwrap().as_deref(), Some("v1"));
    assert_eq!(host.agent_running.as_deref(), Some("v1"));
    assert_eq!(
        host.proxy_alive_pid(),
        Some(original_pid),
        "live proxy PID must remain untouched when agent fails and rolls back"
    );
    assert_proxy_serves_http(listen);
    assert!(root.join("v0").is_dir(), "rollback must not prune versions");
}
