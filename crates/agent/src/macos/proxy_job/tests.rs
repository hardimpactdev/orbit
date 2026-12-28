use std::{
    io::{BufRead as _, BufReader},
    net::Ipv4Addr,
    process::{Child, Command, Stdio},
};

use orbit_ai_forwarder::{
    Access, CredentialDecision, CredentialVerifier, InstanceCredential, Pending, Router, RouterKey,
    Upstream, Upstreams,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

use super::*;
use crate::proxy_checks::{Checks, testing};

const GUEST: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 64, 9));
const KEY: &str = "instance-7.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const PROOF_VALUE: &str = "fake-node-proof";
const ROUTER_KEY: &str = "fake-router-key";

fn prepare(state: &Path, clones: &Clones, proof: &str) -> anyhow::Result<UnixListener> {
    ProxyState::prepare(state, clones)?.checks(proof)
}

struct Hub;
impl CredentialVerifier for Hub {
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(async move {
            if key.expose() == KEY {
                CredentialDecision::Verified {
                    instance_id: 7,
                    guarded: false,
                }
            } else {
                CredentialDecision::Unknown
            }
        })
    }
}

/// The node's own access: the router it holds a key for.
struct Node(SocketAddr);
impl Upstreams for Node {
    fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
        let upstream = if key.expose() == KEY {
            Upstream::Direct(Router {
                url: format!("http://{}/router", self.0),
                key: RouterKey::new(ROUTER_KEY.into()),
            })
        } else {
            Upstream::Refused(CredentialDecision::Unknown)
        };
        Box::pin(std::future::ready(upstream))
    }
}

fn checks(listener: UnixListener, hub: SocketAddr) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let checks = Checks {
        credentials: Hub,
        upstreams: Node(hub),
        origin: move || std::future::ready(Some(hub)),
        active: || std::future::ready(true),
    };
    tokio::spawn(checks.serve(listener))
}

// Only replace the bridge address and the remote NATS answers in the offline test.
// Each agent process owns the real checks socket and revision lock.
#[tokio::test]
async fn proxy_job_child() {
    let Ok(role) = std::env::var("ORBIT_TEST_PROXY_CHILD") else {
        return;
    };
    let dir = Path::new("proxy");
    if role == "agent" {
        let clones = Clones::new();
        clones.register(7, Some(GUEST));
        let listener = prepare(Path::new("."), &clones, PROOF_VALUE).unwrap();
        let hub = fs::read_to_string("hub").unwrap().parse().unwrap();
        let task = checks(listener, hub);
        println!("READY agent");
        task.await.unwrap().unwrap();
    } else if role == "bridge" {
        check_bridge_rebind().await;
    } else if role == "restart" {
        check_restart().await;
    } else {
        let listener = bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let door = services(dir)
            .unwrap()
            .with_peer_identity(move |_| Box::pin(owner(dir, GUEST)));
        println!("READY {}", listener.local_addr().unwrap());
        door.serve(listener, |peer| peer.is_loopback())
            .await
            .unwrap();
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.0.wait().unwrap();
    }
}

fn child_command(role: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env_clear()
        .env("ORBIT_TEST_PROXY_CHILD", role)
        .args([
            "--exact",
            "macos::proxy_job::tests::proxy_job_child",
            "--nocapture",
        ])
        .stdout(Stdio::piped());
    command
}

fn start(dir: &Path, role: &str) -> (Process, String) {
    let mut child = Process(child_command(role).current_dir(dir).spawn().unwrap());
    let stdout = BufReader::new(child.0.stdout.take().unwrap());
    let ready = stdout
        .lines()
        .map_while(Result::ok)
        .find_map(|line| line.split_once("READY ").map(|(_, value)| value.to_owned()))
        .expect("child failed before readiness");
    (child, ready)
}

async fn send(proxy: SocketAddr, route: &str, body: &str, length: usize) -> TcpStream {
    let mut guest = TcpStream::connect(proxy).await.unwrap();
    guest.write_all(format!("{route} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {KEY}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").as_bytes()).await.unwrap();
    guest
}

async fn response(mut stream: TcpStream) -> String {
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text
}

async fn status(proxy: SocketAddr) -> u16 {
    let guest = send(proxy, "GET /api/v1/annotations", "", 0).await;
    response(guest)
        .await
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}

async fn annotation_hub(listener: UnixListener) {
    let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _checks = checks(listener, hub.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/api/v1/annotations",
        axum::routing::get(|| async { axum::http::StatusCode::NO_CONTENT }),
    );
    tokio::spawn(async move { axum::serve(hub, app).await.unwrap() });
}

#[tokio::test]
async fn proxy_job_registration_reaches_running_job() {
    let dir = tempfile::tempdir().unwrap();
    let clones = Clones::new();
    let listener = prepare(dir.path(), &clones, PROOF_VALUE).unwrap();
    annotation_hub(listener).await;
    let (_job, addr) = start(dir.path(), "proxy");
    let addr = addr.parse().unwrap();
    assert_eq!(status(addr).await, 403);
    clones.register(7, Some(GUEST));
    assert_eq!(status(addr).await, 204);
    clones.register(8, Some(GUEST));
    assert_eq!(status(addr).await, 403);
    clones.revoke(8);
    assert_eq!(status(addr).await, 204);
    clones.revoke(7);
    assert_eq!(status(addr).await, 403);
}

#[test]
fn proxy_job_restart_rebuilds_clones_from_owner_list() {
    // Another test forking with the revision descriptor would keep its lock alive.
    isolated("restart");
}

async fn check_restart() {
    let dir = tempfile::tempdir().unwrap();
    let clones = Clones::new();
    clones.register(7, Some(GUEST));
    let listener = prepare(dir.path(), &clones, PROOF_VALUE).unwrap();
    annotation_hub(listener).await;
    for _ in 0..2 {
        let (_job, addr) = start(dir.path(), "proxy");
        assert_eq!(status(addr.parse().unwrap()).await, 204);
    }
    drop(clones);
    tokio::time::pause();
    assert_eq!(
        owner(&dir.path().join("proxy"), GUEST).await,
        PeerIdentity::Unavailable
    );
}

async fn read_through(stream: &mut TcpStream, end: &str) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(end.as_bytes()) {
        bytes.push(stream.read_u8().await.unwrap());
        assert!(bytes.len() < 8192);
    }
    String::from_utf8(bytes).unwrap()
}

/// The standalone door of a Mac that just started, beside a Hub at `437e9493`: its recorded documents name no origin and
/// tag the clone as guarded, so the Hub's address comes from the internet policy the agent keeps in the same directory.
#[tokio::test]
async fn proxy_job_cold_start_beside_the_previous_hub_keeps_direct_models_and_annotations() {
    let (router, hub, next) = (
        testing::Site::start().await,
        testing::Site::start().await,
        testing::Site::start().await,
    );
    let state = tempfile::tempdir().unwrap();
    let clones = Clones::new();
    clones.register(7, Some(GUEST));
    let listener = prepare(state.path(), &clones, PROOF_VALUE).unwrap();
    let dir = state.path().join("proxy");
    let policy = serde_json::json!({"revision": 1, "origin": hub.address, "instances": {}});
    fs::write(dir.join("egress.json"), policy.to_string()).unwrap();

    let access = Arc::<Access>::default();
    assert!(access.replace(testing::previous_state(router.address), &testing::open));
    let checks = Checks {
        credentials: Hub,
        upstreams: Arc::clone(&access),
        origin: crate::proxy_checks::origin(Arc::clone(&access), dir.clone()),
        active: || std::future::ready(true),
    };
    tokio::spawn(checks.serve(listener));
    let owners = dir.clone();
    let door = services(&dir).unwrap().with_peer_identity(move |_| {
        let owners = owners.clone();
        Box::pin(async move { owner(&owners, GUEST).await })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(door.serve(listener, |_| true));

    testing::model(address, 'A', &router).await;
    testing::annotation(address, 'A', &hub, PROOF_VALUE).await;
    // The job of the previous release runs beside this agent until its replacement is ready. It knows no origin of its own.
    let state = testing::ask(&dir.join(CHECKS), serde_json::json!("State")).await;
    assert_eq!(state[0], true);
    assert_eq!(state[1]["origin"], hub.address.to_string());
    let mut upgraded = testing::previous_state(router.address);
    upgraded.origin = Some(next.address);
    access.replace(upgraded, &testing::open);
    testing::annotation(address, 'A', &next, PROOF_VALUE).await;
    assert!(access.apply(testing::previous_issued(), &testing::open));
    testing::model(address, 'B', &router).await;
}

/// A rollback puts the previous agent back first, so this release's job runs beside it for a while.
#[tokio::test]
async fn proxy_job_serves_beside_an_agent_of_the_previous_release() {
    let (router, hub) = (testing::Site::start().await, testing::Site::start().await);
    let state = tempfile::tempdir().unwrap();
    let clones = Clones::new();
    clones.register(7, Some(GUEST));
    let listener = prepare(state.path(), &clones, PROOF_VALUE).unwrap();
    let url = format!("http://{}/router", router.address);
    testing::previous_agent(listener, &url, "node-secret", Some(hub.address));
    let dir = state.path().join("proxy");
    let owners = dir.clone();
    let door = services(&dir).unwrap().with_peer_identity(move |_| {
        let owners = owners.clone();
        Box::pin(async move { owner(&owners, GUEST).await })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(door.serve(listener, |_| true));

    testing::model(address, 'A', &router).await;
    testing::annotation(address, 'A', &hub, PROOF_VALUE).await;
}

#[tokio::test]
async fn proxy_job_stream_survives_agent_restart() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let hub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        fs::write(
            dir.path().join("hub"),
            hub.local_addr().unwrap().to_string(),
        )
        .unwrap();
        let (first, _) = start(dir.path(), "agent");
        let (proxy, addr) = start(dir.path(), "proxy");
        let addr = addr.parse().unwrap();
        let body = r#"{"model":"test"}"#;
        let mut guest = send(addr, "POST /v1/responses", body, body.len()).await;
        let (mut model, _) = hub.accept().await.unwrap();
        let request = read_through(&mut model, body).await;
        assert!(!request.contains(KEY));
        assert!(request.starts_with("POST /router/v1/responses "));
        assert!(request.contains(&format!("Bearer {ROUTER_KEY}")));
        assert!(!request.contains(PROOF_VALUE));
        model
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfirst")
            .await
            .unwrap();
        // The reply keeps its length. In chunks, the guest would read the framing with the rest.
        let head = read_through(&mut guest, "first").await.to_ascii_lowercase();
        assert!(head.contains("content-length: 9\r\n"), "{head}");
        assert!(!head.contains("transfer-encoding"), "{head}");

        let mut upload = send(addr, "PUT /api/v1/annotations/5/screenshot", "abc", 6).await;
        let (mut asset, _) = hub.accept().await.unwrap();
        let request = read_through(&mut asset, "abc").await;
        assert!(request.starts_with("PUT /api/v1/annotations/5/screenshot "));
        assert!(request.contains("x-orbit-instance: 7") && request.contains(PROOF_VALUE));

        let pid = first.0.id();
        drop(first);
        let (second, _) = start(dir.path(), "agent");
        assert_ne!(pid, second.0.id());

        model.write_all(b"last").await.unwrap();
        assert_eq!(response(guest).await, "last");
        upload.write_all(b"def").await.unwrap();
        assert_eq!(read_through(&mut asset, "def").await, "def");
        asset
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert!(response(upload).await.starts_with("HTTP/1.1 201"));
        // A new request also reaches the replacement agent through the same job.
        let guest = send(addr, "GET /api/v1/annotations", "", 0).await;
        read_through(&mut asset, "\r\n\r\n").await;
        asset
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        assert!(response(guest).await.starts_with("HTTP/1.1 204"));
        drop(proxy);
    })
    .await
    .expect("proxy transfer stalled");
}

#[test]
fn proxy_job_waits_for_bridge_and_rebinds() {
    // A concurrent fork in another test can keep the listening socket open
    // until exec. Give the bridge sole ownership of its descriptors.
    isolated("bridge");
}

fn isolated(role: &str) {
    let output = child_command(role).output().unwrap();
    assert!(
        output.status.success(),
        "{role} child exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

// Keep the revision locked across listener changes. Loopback has no owner
// in this current inventory, so a restricted policy still denies it.
fn publish_bridge_state(dir: &Path) -> Clones {
    let file = Publish::new(0o600);
    file.write(&dir.join(PROOF), PROOF_VALUE.as_bytes())
        .unwrap();
    let clones = Clones::new();
    clones.publish_to(dir, file).unwrap();
    clones
}

async fn check_bridge_rebind() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().to_owned();
    let _clones = publish_bridge_state(&dir);
    let (doors, listeners) = loopback_doors();
    let addr = doors.services;
    let internet_addr = doors.internet;
    drop(listeners);
    let (tx, network) = mpsc::channel(1);
    let present = Arc::new(AtomicBool::new(false));
    let up = present.clone();
    let (observed, mut changes) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        bridge(
            &dir,
            doors,
            None,
            network,
            || {
                let value = up.load(Ordering::Acquire);
                observed.send(value).unwrap();
                value
            },
            std::future::pending(),
        )
        .await
        .unwrap();
    });
    assert_eq!(changes.recv().await, Some(false));
    assert!(!reachable(addr).await);
    for _ in 0..2 {
        present.store(true, Ordering::Release);
        tx.send(()).await.unwrap();
        assert_eq!(changes.recv().await, Some(true));
        assert!(
            tokio::task::spawn_blocking(move || swap::services_ready(addr, std::process::id()))
                .await
                .unwrap()
        );
        let reply =
            response(send(internet_addr.into(), "GET http://hub.orbit/", "", 0).await).await;
        assert!(
            reply.starts_with("HTTP/1.1 403") && reply.ends_with("forbidden"),
            "{reply}"
        );
        // The live job consumes the same revisioned policy as Linux.
        let policy = temp.path().join("egress.json");
        fs::write(
            &policy,
            br#"{"revision":1,"origin":null,"instances":{"7":{"allow":["listed.example"]}}}"#,
        )
        .unwrap();
        let reply =
            response(send(internet_addr.into(), "GET http://hub.orbit/", "", 0).await).await;
        assert!(reply.ends_with("egress.identity_unavailable"), "{reply}");
        fs::remove_file(policy).unwrap();
        present.store(false, Ordering::Release);
        tx.send(()).await.unwrap();
        // Both the serving loop and the next bind decision see the loss.
        assert_eq!(changes.recv().await, Some(false));
        assert_eq!(changes.recv().await, Some(false));
        assert!(!reachable(addr).await);
        assert!(!reachable(internet_addr.into()).await);
    }
    task.abort();
}

fn listener() -> (Local, SocketAddr) {
    let listener = bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            stream.write_all(b"old").await.unwrap();
        }
    });
    (
        Local {
            services: Some(AbortOnDrop(task)),
            internet: None,
        },
        addr,
    )
}

#[tokio::test]
async fn proxy_job_handover_waits_for_ready() {
    let (mut serving, addr) = listener();
    let dir = tempfile::tempdir().unwrap();
    Publish::new(0o600)
        .write(&dir.path().join(PROOF), PROOF_VALUE.as_bytes())
        .unwrap();
    let mut job = None;
    let mut probes = 0;
    handover(
        &mut serving,
        || true,
        || {
            probes += 1;
            if probes == 2 {
                let socket = bind(addr).unwrap();
                let door = services(dir.path()).unwrap();
                job = Some(tokio::spawn(door.serve_until(
                    socket,
                    clone_peer,
                    Some(addr.ip()),
                    std::future::pending(),
                )));
            }
            async move {
                tokio::task::spawn_blocking(move || swap::services_ready(addr, std::process::id()))
                    .await
                    .unwrap()
            }
        },
    )
    .await
    .unwrap();
    assert!(serving.services.is_none() && serving.internet.is_none());
    assert_eq!(probes, 2);
    job.unwrap().abort();
}

#[tokio::test(start_paused = true)]
async fn proxy_job_drain_preserves_listener_and_readiness_budget() {
    let (mut serving, addr) = listener();
    let start = Instant::now();
    let drain = Duration::from_secs(45);
    wait_for_drain(
        || {
            std::future::ready(Ok(if start.elapsed() < drain {
                ProxyInstall::Draining
            } else {
                ProxyInstall::Installed
            }))
        },
        || assert!(!serving.services.as_ref().unwrap().0.is_finished()),
    )
    .await
    .unwrap();
    assert_eq!(start.elapsed(), drain);
    assert_eq!(
        response(TcpStream::connect(addr).await.unwrap()).await,
        "old"
    );

    let bootstrapped = Instant::now();
    handover(
        &mut serving,
        || true,
        || std::future::ready(bootstrapped.elapsed() >= Duration::from_secs(29)),
    )
    .await
    .unwrap();
    assert!(serving.services.is_none() && serving.internet.is_none());
    assert_eq!(bootstrapped.elapsed(), Duration::from_secs(29));
}

#[tokio::test(start_paused = true)]
async fn proxy_job_not_ready_restores_in_process_listener() {
    let (mut serving, addr) = listener();
    let start = tokio::time::Instant::now();
    handover(&mut serving, || true, || std::future::ready(false))
        .await
        .unwrap_err();
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert_eq!(
        response(TcpStream::connect(addr).await.unwrap()).await,
        "old"
    );
}

/// `checks.sock` can answer with the router key, and every `nobody` process shares its group.
#[test]
fn proxy_job_state_folder_keeps_other_nobody_processes_out() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("agent");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    let storage = ProxyState::prepare(&state, &Clones::new()).unwrap();
    assert!(matches!(storage, ProxyState::Shared(..)));
    assert_eq!(state.metadata().unwrap().mode() & 0o777, 0o700);
    // A state folder that is not the agent's own exposes no socket.
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&state, &link).unwrap();
    let storage = ProxyState::prepare(&link, &Clones::new()).unwrap();
    assert!(storage.checks(PROOF_VALUE).is_err());
}

#[tokio::test]
async fn proxy_job_no_secret_in_args_or_env() {
    let dir = tempfile::tempdir().unwrap();
    let seed = nkeys::KeyPair::new_user().seed().unwrap();
    let proof =
        orbit_ai_forwarder::node_proof(&nkeys::KeyPair::from_seed(&seed).unwrap(), "test", "node")
            .unwrap();
    let clones = Clones::new();
    let _listener = prepare(dir.path(), &clones, &proof).unwrap();
    let state = dir.path().join("proxy");
    for name in [PROOF, "owners.json", "owners.revision"] {
        let path = state.join(name);
        assert!(matches!(
            path.metadata().unwrap().mode() & 0o777,
            0o600 | 0o640
        ));
        assert!(!fs::read_to_string(path).unwrap().contains(&seed));
    }
    let plist = ProxyJob::definition(dir.path()).unwrap();
    assert!(plist.contains("<string>proxy</string>"));
    assert!(plist.contains("<string>--state-dir</string>"));
    assert!(plist.contains(dir.path().to_str().unwrap()));
    assert_eq!(plist.matches("<string>").count(), 7);
    assert!(plist.contains("<key>StandardOutPath</key>") && plist.contains("/proxy.log</string>"));
    assert!(!plist.contains("EnvironmentVariables"));
    assert!(!plist.contains(&seed) && !plist.contains(&proof));
    fs::set_permissions(state.join("owners.json"), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(owner(&state, GUEST).await, PeerIdentity::Unavailable);
    fs::set_permissions(state.join(PROOF), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(services(&state).is_err());
}

#[test]
fn mac_internet_door_job_uses_bridge_owners_and_local_policy() {
    let dir = Path::new("proxy");
    let config = internet(dir, INTERNET);
    assert_eq!(config.listen.to_string(), "192.168.64.1:3128");
    assert_eq!(config.client_cidr.to_string(), "192.168.64.0/24");
    assert_eq!(config.domain_mode, orbit_proxy::DomainMode::LogOnly);
    assert_eq!(config.owner_dir, dir);
    assert_eq!(config.policy_dir, dir);
    assert!(config.upstream_proxy.is_none());
}

// Keep the real CONNECT protocol, validation and drain. Only the validated
// public address is redirected to an isolated loopback origin.
struct Origin(SocketAddr);

impl orbit_proxy::Dialer for Origin {
    fn resolve(
        &self,
        _: String,
        _: u16,
    ) -> std::pin::Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + '_>> {
        panic!("literal IP must not require DNS")
    }

    fn connect(
        &self,
        addr: SocketAddr,
    ) -> std::pin::Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send + '_>> {
        assert_eq!(addr.to_string(), "93.184.216.34:443");
        Box::pin(TcpStream::connect(self.0))
    }
}

async fn tunnel(addr: SocketAddr, origin: &TcpListener) -> (TcpStream, TcpStream) {
    let mut guest = TcpStream::connect(addr).await.unwrap();
    guest
        .write_all(b"CONNECT 93.184.216.34:443 HTTP/1.1\r\nHost: 93.184.216.34:443\r\n\r\n")
        .await
        .unwrap();
    let reply = read_through(&mut guest, "\r\n\r\n").await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    (guest, origin.accept().await.unwrap().0)
}

fn loopback_doors() -> (Doors, Listeners) {
    let listeners = Doors {
        services: (Ipv4Addr::LOCALHOST, 0).into(),
        internet: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    }
    .bind()
    .unwrap();
    let SocketAddr::V4(internet) = listeners.internet.local_addr().unwrap() else {
        unreachable!()
    };
    (
        Doors {
            services: listeners.services.local_addr().unwrap(),
            internet,
        },
        listeners,
    )
}

#[tokio::test]
async fn mac_internet_door_covers_open_connect_during_job_replacement() {
    tokio::time::timeout(Duration::from_secs(30), check_internet_handover())
        .await
        .expect("proxy handover stalled");
}

async fn check_internet_handover() {
    let dir = tempfile::tempdir().unwrap();
    let _clones = publish_bridge_state(dir.path());
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dialer = Arc::new(Origin(origin.local_addr().unwrap()));
    let (doors, old) = loopback_doors();
    let addr = doors.internet.into();
    let stop = tokio_util::sync::CancellationToken::new();
    let draining = orbit_proxy::serve_listener(
        old.internet,
        internet(dir.path(), doors.internet),
        dialer.clone(),
        stop.cancelled(),
    );
    tokio::pin!(draining);
    let (mut guest, mut upstream) = tokio::select! {
        pair = tunnel(addr, &origin) => pair,
        result = &mut draining => panic!("old proxy exited: {result:?}"),
    };
    let mut local = Local::default();
    local.start(doors, dir.path(), &services, dialer);
    assert!(local.services.is_some() && local.internet.is_some());
    drop(old.services);
    stop.cancel();
    // Drive the old accept loop into drain before issuing a second CONNECT.
    assert!(futures::poll!(&mut draining).is_pending());
    let (mut second, mut second_upstream) = tunnel(addr, &origin).await;
    guest.write_all(b"first").await.unwrap();
    assert_eq!(read_through(&mut upstream, "first").await, "first");
    drop((guest, upstream));
    draining.await.unwrap();

    let next = doors.bind().unwrap();
    let (_events, network) = mpsc::channel(1);
    let path = dir.path().to_owned();
    let replacement = tokio::spawn(async move {
        bridge(
            &path,
            doors,
            Some(next),
            network,
            || true,
            std::future::pending(),
        )
        .await
    });
    handover(
        &mut local,
        || true,
        || async {
            tokio::task::spawn_blocking(move || {
                swap::services_ready(doors.services, std::process::id())
            })
            .await
            .unwrap()
        },
    )
    .await
    .unwrap();
    assert!(local.services.is_none() && local.internet.is_none());
    second.write_all(b"second").await.unwrap();
    assert_eq!(read_through(&mut second_upstream, "second").await, "second");
    let reply = response(send(addr, "GET http://hub.orbit/", "", 0).await).await;
    assert!(reply.ends_with("forbidden"), "{reply}");
    replacement.abort();
}

#[tokio::test]
async fn mac_internet_door_fallback_without_a_proxy_job_tracks_policy() {
    let dir = tempfile::tempdir().unwrap();
    let clones = Clones::new();
    clones.register(7, Some(GUEST));
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("proxy")).unwrap();
    let storage = ProxyState::prepare(dir.path(), &clones).unwrap();
    assert!(storage.checks(PROOF_VALUE).is_err());
    assert_eq!(storage.dir().metadata().unwrap().mode() & 0o077, 0);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    assert_eq!(
        identity::resolve(storage.dir(), GUEST).await,
        Identity::Instance(7)
    );
    assert!(!storage.dir().join(PROOF).exists());
    let (doors, listeners) = loopback_doors();
    drop(listeners);
    let mut local = Local::default();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    local.start(
        doors,
        storage.dir(),
        &|_: &Path| anyhow::bail!("services unavailable"),
        Arc::new(Origin(origin.local_addr().unwrap())),
    );
    let addr = doors.internet.into();
    drop(tunnel(addr, &origin).await);
    let reply = response(send(addr, "GET http://192.168.64.1/", "", 0).await).await;
    assert!(reply.ends_with("forbidden"), "{reply}");
    fs::write(
        storage.dir().join("egress.json"),
        br#"{"revision":1,"origin":null,"instances":{"7":{"allow":["listed.example"]}}}"#,
    )
    .unwrap();
    // Loopback has no owner and must be denied under the updated restriction.
    let reply = response(send(addr, "GET http://example.org/", "", 0).await).await;
    assert!(reply.ends_with("egress.identity_unavailable"), "{reply}");
}
