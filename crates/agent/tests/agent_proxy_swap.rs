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
    Health, runtime,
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
    notify: UnixDatagram,
    successor: Option<u32>,
    parent: TcpListener,
    agent_pid: u32,
    agent_running: Option<String>,
    agent_good: Vec<String>,
    start: Instant,
    elapsed: Duration,
}

impl RealProxyHost {
    fn new(plan: Plan, listen: SocketAddr, agent_good: &[&str]) -> Self {
        let notify = UnixDatagram::bind(plan.state.join("notify")).unwrap();
        notify
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        Self {
            notify,
            successor: None,
            parent: TcpListener::bind("127.0.0.1:0").unwrap(),
            agent_running: Some(plan.previous.clone()),
            plan,
            listen,
            services: free_loopback_addr(),
            proxy_child: None,
            agent_pid: 1000,
            agent_good: agent_good.iter().map(|v| (*v).to_owned()).collect(),
            start: Instant::now(),
            elapsed: Duration::ZERO,
        }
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
            .env(
                "UPSTREAM_PROXY",
                format!("http://{}", self.parent.local_addr().unwrap()),
            )
            .env("ORBIT_PROXY_SERVICES", self.services.to_string())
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
        let old = self.proxy_alive_pid().unwrap();
        kill_process(Pid::from_raw(old as i32).unwrap(), Signal::HUP).unwrap();
        // Simulate systemd's notify socket, including acknowledgement of its
        // barrier (recv drops the accompanying file descriptor).
        let mut bytes = [0; 512];
        let Ok(count) = self.notify.recv(&mut bytes) else {
            return false;
        };
        let message = std::str::from_utf8(&bytes[..count]).unwrap();
        self.successor = message
            .lines()
            .find_map(|line| line.strip_prefix("MAINPID=")?.parse().ok());
        let count = self.notify.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..count], b"BARRIER=1");
        self.successor.is_some()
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
        swap::services_ready(self.services, pid)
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

/// Sends a real HTTP proxy request for a blocked `.orbit` TLD to prove `orbit-agent proxy`
/// (not merely an open socket) is serving and enforcing policy on `addr`.
fn assert_proxy_serves_http(addr: SocketAddr) {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).expect("connect to proxy");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set read timeout");
    stream
        .write_all(b"GET http://blocked.orbit/ HTTP/1.1\r\nHost: blocked.orbit\r\nConnection: close\r\n\r\n")
        .expect("send HTTP proxy request");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .expect("read proxy HTTP response");
    assert!(
        response.starts_with("HTTP/1.1 403"),
        "expected orbit-proxy 403 for private .orbit TLD, got: {response:?}"
    );
}

#[test]
#[ignore = "starts real proxy processes on loopback and uses wall-clock time"]
fn real_proxy_follows_agent_upgrade_and_serves_on_new_binary() {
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
    let old_pid = host.proxy_alive_pid().expect("v1 proxy alive");
    let old_exe = fs::read_link(format!("/proc/{old_pid}/exe")).expect("read v1 proxy exe");
    assert_eq!(
        runtime::version_for_root(&root, &old_exe).as_deref(),
        Some("v1")
    );
    assert_proxy_serves_http(listen);

    let mut download = TcpStream::connect(listen).unwrap();
    download
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    download.write_all(b"GET http://example.org/package HTTP/1.1\r\nHost: example.org\r\nConnection: close\r\n\r\n").unwrap();
    let (mut upstream, _) = host.parent.accept().unwrap();
    upstream
        .set_read_timeout(Some(Duration::from_secs(5)))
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

    let services = host.services;
    let record = std::thread::scope(|scope| {
        let (finished, until) = std::sync::mpsc::channel::<()>();
        let connections = scope.spawn(move || {
            loop {
                for address in [listen, services] {
                    TcpStream::connect_timeout(&address, Duration::from_secs(1))
                        .expect("neither listener may refuse a connection during reload");
                }
                if !matches!(
                    until.recv_timeout(Duration::from_millis(2)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        });
        let result = swap::run(&plan, &mut host);
        drop(finished);
        connections.join().unwrap();
        result.unwrap()
    });
    assert_eq!(record.outcome, InstallOutcome::Installed, "{record:?}");
    assert_eq!(runtime::current(&root).unwrap().as_deref(), Some("v2"));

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
        runtime::version_for_root(&root, &new_exe).as_deref(),
        Some("v2"),
        "real /proc/<pid>/exe must resolve to upgraded v2 binary: {}",
        new_exe.display()
    );
    assert_proxy_serves_http(listen);
    assert!(!root.join("v0").exists(), "superseded v0 folder pruned");
    assert!(root.join("v1").is_dir(), "rollback target v1 preserved");
    assert!(root.join("v2").is_dir(), "active version v2 preserved");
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
