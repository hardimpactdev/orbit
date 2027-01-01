//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's NATS seed
//! never admits a request. Every request is checked: a model request against the node's own copy of the active credentials
//! ([`orbit_ai_forwarder::Access`]), an annotation or device request by the Hub. So a revoked credential is refused at once
//! and stays refused after a restart, a wake or a seed rotation. A credential names its container, but it is a bearer
//! secret, so each request must also match the agent-published bridge owner used by the internet proxy.
//!
//! # Upstream
//!
//! Model requests go straight to the AI router with the node's own key, and never through the Hub. The agent holds the key
//! in memory and gives it to the services door for an admitted request only.

use std::{
    net::IpAddr,
    os::unix::fs::{PermissionsExt as _, chown},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Context as _;
use orbit_ai_forwarder::{
    ANSWER, CredentialClient, Forwarder, Notice, PeerIdentity, SccacheBucket, SccacheCache,
    SccachePeer, Uplink, follow_access_over, node_proof,
};
use orbit_proto::ask;
use orbit_proto::seal::SealKey;
use orbit_proxy::identity::{self, Identity, SccacheAccess, SccacheDomain};
use tokio::{
    net::UnixListener,
    sync::{Notify, watch},
};

use crate::{
    Config, credentials,
    executor::roles::{self, ai_forwarder::Activation},
    proxy_checks::{self, Agent, Checks},
};

/// The pause after the Hub did not say whether the node forwards models, such as while it restarts.
const ACTIVATION_RETRY: Duration = Duration::from_secs(2);

fn socket_path(directory: &Path) -> PathBuf {
    directory.with_extension("checks.sock")
}

/// Grant an installed proxy access to its local checks and a signed proof only.
pub(crate) fn prepare(directory: &Path, gid: u32) -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let seed = zeroize::Zeroizing::new(credentials::nats_seed(&config.nats_credentials)?);
    let proof = node_proof(
        &nkeys::KeyPair::from_seed(&seed)?,
        &config.subject_prefix,
        &config.node,
    )?;
    orbit_atomic_file::Publish::new(0o640)
        .owner(0, gid)
        .write_if_changed(&directory.join("node.proof"), proof.as_bytes())?;
    chown(socket_path(directory), Some(0), Some(gid))?;
    Ok(())
}

/// The services door. It serves the node's compiler cache from `sccache`, when the unit names that folder.
pub(crate) fn services(
    config: &orbit_proxy::Config,
    sccache: Option<PathBuf>,
) -> anyhow::Result<Forwarder> {
    let dir = config.owner_dir.clone();
    let policies = config.policy_dir.clone();
    let agent = Agent(socket_path(&dir));
    let door = Forwarder::new(agent.clone(), agent.clone(), move || {
        let (agent, dir, policies) = (agent.clone(), dir.clone(), policies.clone());
        Box::pin(async move {
            let proof = tokio::fs::read_to_string(dir.join("node.proof"))
                .await
                .ok()?;
            agent.bridge_state(&policies, proof).await
        })
    })?
    .with_peer_identity(peer_resolver(config.owner_dir.clone()))
    .with_devices();
    Ok(match sccache {
        Some(folder) => door.with_sccache(
            SccacheCache::new(folder),
            sccache_resolver(config.owner_dir.clone()),
        ),
        None => door,
    })
}

pub(crate) async fn run(
    uplink: Uplink,
    ctx: Arc<crate::executor::Context>,
    connected: orbit_ai_forwarder::Connection,
    seal: Arc<SealKey>,
    direct: DirectReady,
) -> anyhow::Result<()> {
    let user = roles::egress::user(&ctx.roles);
    let path = socket_path(&roles::egress::owners::directory(&user));
    // Bind privately, then atomically replace the socket left by a previous
    // agent. The proxy reconnects on every request, including after a restart.
    let staging = tempfile::tempdir_in("/run")?;
    let socket = staging.path().join("checks");
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;
    if let Ok(gid) = crate::executor::group_id(&user) {
        chown(&socket, Some(0), Some(gid))?;
    }
    std::fs::rename(socket, path)?;
    let settings = ctx.roles.clone();
    let checks = Checks {
        credentials: CredentialClient::over(uplink.clone()),
        upstreams: Arc::clone(&ctx.model_access),
        origin: proxy_checks::origin(
            Arc::clone(&ctx.model_access),
            crate::egress_policy::directory(&user),
        ),
        active: move || std::future::ready(roles::ai_forwarder::enabled(&settings)),
    };
    let open = |sealed: &str| credentials::open_text(&seal, sealed);
    tokio::select! {
        result = checks.serve(listener) => result,
        result = follow_access_over(&uplink, connected.clone(), &ctx.model_access, &open) => result,
        result = direct.follow(ctx.model_access.ready(), ctx.model_forwarding.subscribe()) => result,
        result = watch_activation(&uplink, &ctx, connected.clone()) => result,
    }
}

/// Whether this node sends model requests straight to the AI router now, for its reports to the Hub.
#[derive(Clone)]
pub(crate) struct DirectReady {
    now: Arc<AtomicBool>,
    /// Wakes the state report, so the Hub hears of a change at once.
    changed: Arc<Notify>,
}

impl DirectReady {
    pub(crate) fn new(changed: Arc<Notify>) -> Self {
        Self {
            now: Arc::default(),
            changed,
        }
    }

    pub(crate) fn get(&self) -> bool {
        self.now.load(Ordering::Acquire)
    }

    pub(crate) fn set(&self, ready: bool) {
        if self.now.swap(ready, Ordering::AcqRel) != ready {
            self.changed.notify_one();
        }
    }

    /// Ready while a router with the node's key is loaded and the node forwards models at all.
    async fn follow(
        &self,
        mut router: watch::Receiver<bool>,
        mut forwarding: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        loop {
            let ready = *router.borrow_and_update() && *forwarding.borrow_and_update();
            self.set(ready);
            tokio::select! {
                changed = router.changed() => changed?,
                changed = forwarding.changed() => changed?,
            }
        }
    }
}

fn peer_resolver(directory: PathBuf) -> impl Fn(IpAddr) -> orbit_ai_forwarder::PeerLookup {
    move |peer| {
        let directory = directory.clone();
        Box::pin(async move {
            match identity::resolve(&directory, peer).await {
                Identity::Instance(id) => {
                    PeerIdentity::Container(crate::executor::instance::container_name(id))
                }
                // An image build holds no Instance and no credential.
                Identity::Builder | Identity::Unknown => PeerIdentity::Unknown,
                _ => PeerIdentity::Unavailable,
            }
        })
    }
}

fn sccache_resolver(directory: PathBuf) -> impl Fn(IpAddr) -> orbit_ai_forwarder::SccacheLookup {
    move |peer| {
        let directory = directory.clone();
        Box::pin(async move {
            match identity::resolve_sccache(&directory, peer).await {
                SccacheAccess::Allowed(SccacheDomain::Unrestricted) => {
                    SccachePeer::Allowed(SccacheBucket::Unrestricted)
                }
                SccacheAccess::Allowed(SccacheDomain::Restricted) => {
                    SccachePeer::Allowed(SccacheBucket::Restricted)
                }
                // A domain this door has no bucket for shares with nobody.
                SccacheAccess::Allowed(_) | SccacheAccess::Denied => SccachePeer::Denied,
                _ => SccachePeer::Unavailable,
            }
        })
    }
}

/// Keep reading activation while a single blocking worker converges the latest
/// request. A disable must take effect even if a previous Instance sync is stuck.
async fn watch_activation(
    uplink: &Uplink,
    ctx: &Arc<crate::executor::Context>,
    connected: orbit_ai_forwarder::Connection,
) -> anyhow::Result<()> {
    let (desired, mut requests) = watch::channel(Activation::Disabled);
    let reconcile = async {
        loop {
            requests.changed().await?;
            let node = Arc::clone(ctx);
            let request = requests.clone();
            if let Err(error) =
                tokio::task::spawn_blocking(move || roles::ai_forwarder::reconcile(&node, &request))
                    .await?
            {
                tracing::warn!(%error, "reconcile model forwarding");
            }
        }
    };
    tokio::select! {
        result = reconcile => result,
        result = read_activation(uplink, ctx, connected, &desired) => result,
    }
}

fn request_activation(
    desired: &watch::Sender<Activation>,
    enabled: &watch::Sender<bool>,
    activation: Activation,
) {
    desired.send_replace(activation);
    if matches!(activation, Activation::Disabled) {
        enabled.send_replace(false);
    }
}

/// Tracks the extension state on the existing agent connection, including after offline changes.
async fn read_activation(
    uplink: &Uplink,
    ctx: &crate::executor::Context,
    mut connected: orbit_ai_forwarder::Connection,
    desired: &watch::Sender<Activation>,
) -> anyhow::Result<()> {
    let mut heard = None;
    loop {
        connected.wait_for(|(_, online)| *online).await?;
        // What the Hub announced before the subscription is in the first answer. The notices come the way that the agent goes.
        let bus = uplink.is_bus();
        if heard.as_ref().is_none_or(|(over, _)| *over != bus) {
            let changes = uplink.changes(Notice::ModelAccess, |prefix, _| {
                orbit_ai_forwarder::activation_changed(prefix)
            });
            heard = Some((bus, changes.await?));
        }
        let Some((_, updates)) = &mut heard else {
            continue;
        };
        let activation = if roles::ai_forwarder::has_app_dev(&ctx.roles) {
            tokio::select! {
                biased;
                update = connected.changed() => { update?; continue; }
                answer = uplink.ask(ask::MODEL_FORWARDING, "", ANSWER) => match answer {
                    Ok(_) => Ok(Activation::Enabled),
                    Err(error) if error.denied() => Ok(Activation::Disabled),
                    Err(error) => Err(error),
                },
            }
        } else {
            Ok(Activation::Disabled)
        };
        let unread = activation.is_err();
        match activation {
            Ok(activation) => request_activation(desired, &ctx.model_forwarding, activation),
            Err(error) => tracing::warn!(%error, "read model forwarding state"),
        }
        tokio::select! {
            update = connected.changed() => update?,
            update = updates.next() => drop(update.context("model forwarding notifications ended")?),
            () = tokio::time::sleep(ACTIVATION_RETRY), if unread => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// The report follows both facts and wakes the observer.
    #[tokio::test]
    async fn direct_readiness_needs_a_loaded_router_and_active_forwarding() {
        let changed = Arc::new(Notify::new());
        let direct = DirectReady::new(Arc::clone(&changed));
        let (router, loaded) = watch::channel(false);
        let (forwarding, active) = watch::channel(false);
        let following = direct.follow(loaded, active);
        tokio::pin!(following);
        for (router_loaded, forwards, ready) in [
            (false, false, false),
            (true, false, false),
            (true, true, true),
            (false, true, false),
            (true, true, true),
            (true, false, false),
        ] {
            let before = direct.get();
            router.send_replace(router_loaded);
            forwarding.send_replace(forwards);
            assert!(futures::poll!(&mut following).is_pending());
            assert_eq!(direct.get(), ready);
            let woken = futures::poll!(std::pin::pin!(changed.notified())).is_ready();
            assert_eq!(woken, before != ready);
        }
    }

    /// Over the message bus: whether the node forwards models is read after each notice, after a refusal that says nothing, and
    /// after a connection whose notices were missed.
    #[tokio::test(flavor = "multi_thread")]
    async fn model_forwarding_over_the_bus_follows_notices_and_reconnects() {
        use crate::test_bus::{Line, eventually};
        use orbit_bus_proto::Refusal;
        use std::sync::Mutex;

        let mut line = Line::start().await;
        // What the Hub says: nothing for active.
        let says = Arc::new(Mutex::new(Some(ask::DENIED)));
        let said = Arc::clone(&says);
        let answer = move |_: &[u8]| match *said.lock().unwrap() {
            None => Ok(Vec::new()),
            Some(code) => Err(Refusal::new(code, "synthetic")),
        };
        line.answer(ask::MODEL_FORWARDING, answer).await;
        let ctx = crate::executor::tests::ctx();
        std::fs::create_dir_all(ctx.roles.role_marks()).unwrap();
        std::fs::write(format!("{}/app-dev", ctx.roles.role_marks()), "").unwrap();
        ctx.model_forwarding.send_replace(true);
        let (state, forwards) = (ctx.roles.state.clone(), ctx.model_forwarding.subscribe());
        let (desired, mut wants) = watch::channel(Activation::Enabled);
        let (uplink, connected) = (line.uplink(), line.connection());
        let reader =
            tokio::spawn(async move { read_activation(&uplink, &ctx, connected, &desired).await });
        let mut next = async |enabled: bool| {
            let wanted = wants.wait_for(|now| matches!(now, Activation::Enabled) == enabled);
            tokio::time::timeout(crate::test_bus::SOON, wanted)
                .await
                .unwrap_or_else(|_| panic!("never {enabled}"))
                .unwrap();
        };
        next(false).await;
        eventually("forwarding stops at once", || !*forwards.borrow()).await;

        *says.lock().unwrap() = None;
        line.notify(Notice::ModelAccess).await;
        next(true).await;
        // A Hub that is not ready says neither, so the node goes on as it is and asks again.
        *says.lock().unwrap() = Some("hub.not_ready");
        line.notify(Notice::ModelAccess).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        next(true).await;
        *says.lock().unwrap() = Some(ask::DENIED);
        next(false).await;

        line.cut().await;
        *says.lock().unwrap() = None;
        line.mend().await;
        next(true).await;
        reader.abort();
        std::fs::remove_dir_all(state).unwrap();
    }

    /// The agent moves to the bus while it runs. What the Hub says there counts from then on, also once NATS is gone.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_model_forwarding_follows_the_agent_to_the_bus() {
        use crate::test_bus::{Line as Bus, NODE, SOON};
        use futures::StreamExt as _;
        use orbit_agent::transport::{Line, Way};
        use orbit_bus_proto::Refusal;
        use std::sync::Mutex;

        let nats = crate::test_nats::Nats::start().await;
        let hub = async_nats::connect(&nats.url).await.unwrap();
        let subject = orbit_ai_forwarder::activation_subject("orbit", NODE);
        let mut asks = hub.subscribe(subject).await.unwrap();
        hub.flush().await.unwrap();
        tokio::spawn(async move {
            while let Some(ask) = asks.next().await {
                hub.publish(ask.reply.unwrap(), "".into()).await.unwrap();
            }
        });
        let mut bus = Bus::start().await;
        let says = Arc::new(Mutex::new(Some(ask::DENIED)));
        let said = Arc::clone(&says);
        let answer = move |_: &[u8]| match *said.lock().unwrap() {
            None => Ok(Vec::new()),
            Some(code) => Err(Refusal::new(code, "synthetic")),
        };
        bus.answer(ask::MODEL_FORWARDING, answer).await;
        let client = async_nats::connect(&nats.url).await.unwrap();
        let over = Uplink::over_nats(client, "orbit", NODE);
        let (_connection, connected) = watch::channel((1, true));
        let line = Line::new(Way::nats(over, connected));

        let ctx = crate::executor::tests::ctx();
        std::fs::create_dir_all(ctx.roles.role_marks()).unwrap();
        std::fs::write(format!("{}/app-dev", ctx.roles.role_marks()), "").unwrap();
        let state = ctx.roles.state.clone();
        let (desired, mut wants) = watch::channel(Activation::Disabled);
        let (uplink, connected) = (line.uplink(), line.connection());
        let reader =
            tokio::spawn(async move { read_activation(&uplink, &ctx, connected, &desired).await });
        let mut next = async |enabled: bool| {
            let wanted = wants.wait_for(|now| matches!(now, Activation::Enabled) == enabled);
            let wanted = tokio::time::timeout(SOON, wanted).await;
            wanted
                .unwrap_or_else(|_| panic!("never {enabled}"))
                .unwrap();
        };
        next(true).await;
        line.go(Way::bus(&bus.node, NODE, |_| {}));
        next(false).await;
        drop(nats);
        *says.lock().unwrap() = None;
        bus.notify(Notice::ModelAccess).await;
        next(true).await;
        assert!(!reader.is_finished());
        reader.abort();
        std::fs::remove_dir_all(state).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn annotation_door_refuses_a_peer_that_does_not_own_the_credential() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("owners.revision"), "1").unwrap();
        std::fs::write(
            dir.path().join("owners.json"),
            r#"{"revision":1,"owners":{"127.0.0.1":2}}"#,
        )
        .unwrap();
        let marker = std::fs::File::open(dir.path().join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        // Peer binding must reject the request before any credential RPC.
        let agent = Agent(dir.path().join("no-agent.sock"));
        let forwarder = Forwarder::new(agent.clone(), agent, || {
            Box::pin(std::future::ready(Some(orbit_ai_forwarder::BridgeState {
                models: false,
                origin: None,
                proof: "proof".into(),
            })))
        })
        .unwrap()
        .with_peer_identity(peer_resolver(dir.path().to_owned()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(forwarder.serve(listener, |_| true));
        let request = || async {
            let mut guest = tokio::net::TcpStream::connect(address).await.unwrap();
            guest.write_all(b"GET /api/v1/annotations HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer instance-1.credential\r\nConnection: close\r\n\r\n").await.unwrap();
            let mut response = String::new();
            guest.read_to_string(&mut response).await.unwrap();
            response
        };
        let response = request().await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(response.contains("model_key_mismatch"), "{response}");

        // An image build may use the internet door, never this one.
        std::fs::write(
            dir.path().join("owners.json"),
            r#"{"revision":1,"owners":{},"builder":"127.0.0.1"}"#,
        )
        .unwrap();
        let response = request().await;
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(response.contains("model_peer_unknown"), "{response}");

        drop(marker);
        let response = request().await;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.contains("model_peer_unavailable"), "{response}");
    }

    /// No agent answers here: the compiler cache needs only the published owners.
    #[tokio::test(start_paused = true)]
    async fn the_compiler_cache_serves_only_the_live_peers_without_the_agent() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = tempfile::tempdir().unwrap();
        let owners = dir.path().join("proxy");
        let folder = dir.path().join("cache");
        std::fs::create_dir(&owners).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let publish = |list: &str| std::fs::write(owners.join("owners.json"), list).unwrap();
        std::fs::write(owners.join("owners.revision"), "1").unwrap();
        let marker = std::fs::File::open(owners.join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        let mut config = orbit_proxy::Config::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.0/8".parse().unwrap(),
        );
        config.owner_dir = owners.clone();
        config.policy_dir = dir.path().to_owned();
        let door = serve(services(&config, Some(folder.clone())).unwrap()).await;
        let plain = serve(services(&config, None).unwrap()).await;
        let put = |door: std::net::SocketAddr| async move {
            let mut guest = tokio::net::TcpStream::connect(door).await.unwrap();
            guest
                .write_all(b"PUT /sccache/a/b/c/abc HTTP/1.1\r\nHost: bridge\r\nContent-Length: 5\r\nConnection: close\r\n\r\nentry")
                .await
                .unwrap();
            let mut response = String::new();
            guest.read_to_string(&mut response).await.unwrap();
            response
        };
        // An owner is no peer, and neither are a list from an older agent and an image build.
        for list in [
            r#"{"revision":1,"owners":{"127.0.0.1":7}}"#,
            r#"{"revision":1,"owners":{"127.0.0.1":7},"sccache_peers":{"127.0.0.2":"restricted"}}"#,
            r#"{"revision":1,"owners":{},"sccache_peers":{"127.0.0.1":"restricted"}}"#,
            r#"{"revision":1,"owners":{},"builder":"127.0.0.1","sccache_peers":{"127.0.0.1":"unrestricted"}}"#,
        ] {
            publish(list);
            let response = put(door).await;
            assert!(response.starts_with("HTTP/1.1 403"), "{list}: {response}");
        }
        // The same request lands where the published domain says. The other domain's entry does not make it a replacement.
        for domain in ["unrestricted", "restricted"] {
            publish(&format!(
                r#"{{"revision":1,"owners":{{"127.0.0.1":7}},"sccache_peers":{{"127.0.0.1":"{domain}"}}}}"#
            ));
            let response = put(door).await;
            assert!(response.starts_with("HTTP/1.1 201"), "{domain}: {response}");
            assert_eq!(
                std::fs::read_to_string(folder.join(domain).join("a/b/c/abc")).unwrap(),
                "entry"
            );
        }
        let response = put(plain).await;
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        drop(marker);
        let response = put(door).await;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
    }

    /// The Hub's record behind the credential checks of the annotation and device routes.
    struct Hub;
    impl orbit_ai_forwarder::CredentialVerifier for Hub {
        fn verify<'a>(
            &'a self,
            _: &'a orbit_ai_forwarder::InstanceCredential,
        ) -> orbit_ai_forwarder::Pending<'a, orbit_ai_forwarder::CredentialDecision> {
            Box::pin(std::future::ready(
                orbit_ai_forwarder::CredentialDecision::Verified {
                    instance_id: 7,
                    guarded: false,
                },
            ))
        }
    }

    /// A node's folders: the bridge owners say that this address is Instance 7, and the internet policy names `hub`. The
    /// owners stay valid while the file is held.
    fn node(root: &Path, hub: std::net::SocketAddr) -> (PathBuf, std::fs::File) {
        let owners = root.join("proxy");
        std::fs::create_dir(&owners).unwrap();
        for (name, body) in [
            ("owners.revision", "1"),
            ("owners.json", r#"{"revision":1,"owners":{"127.0.0.1":7}}"#),
            ("node.proof", "signed"),
        ] {
            std::fs::write(owners.join(name), body).unwrap();
        }
        let marker = std::fs::File::open(owners.join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        let policy = serde_json::json!({"revision":1,"origin":hub,"instances":{}});
        std::fs::write(root.join("egress.json"), policy.to_string()).unwrap();
        (owners, marker)
    }

    async fn serve(door: Forwarder) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(door.serve(listener, |_| true));
        address
    }

    fn this_door(root: &Path, owners: &Path) -> Forwarder {
        let mut config = orbit_proxy::Config::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.0/8".parse().unwrap(),
        );
        config.owner_dir = owners.to_owned();
        config.policy_dir = root.to_owned();
        services(&config, None).unwrap()
    }

    /// This agent on a node that just started, beside a Hub at `60f6ad36`, behind its own door and behind the door of that
    /// release, which stays until the agent proved healthy. Models go straight to the router. Until the Hub names its
    /// origin, its address for the other routes comes from the internet policy.
    #[tokio::test]
    async fn this_agent_serves_its_own_door_and_the_previous_one_beside_the_previous_hub() {
        use crate::proxy_checks::testing::{
            self, PreviousDoor, Site, annotation, devices, model, revoked_model,
        };

        let (router, hub, next) = (
            Site::start().await,
            Site::start().await,
            Site::start().await,
        );
        let root = tempfile::tempdir().unwrap();
        let (owners, _marker) = node(root.path(), hub.address);
        let access = Arc::new(orbit_ai_forwarder::Access::default());
        assert!(access.replace(
            testing::previous_state(router.address, None),
            &testing::open
        ));
        let checks = Checks {
            credentials: Hub,
            upstreams: Arc::clone(&access),
            origin: proxy_checks::origin(Arc::clone(&access), root.path().to_owned()),
            active: || std::future::ready(true),
        };
        tokio::spawn(checks.serve(UnixListener::bind(socket_path(&owners)).unwrap()));
        let previous = PreviousDoor(socket_path(&owners))
            .open(root.path().to_owned(), "signed")
            .with_peer_identity(peer_resolver(owners.clone()))
            .with_devices();
        let doors = [
            serve(this_door(root.path(), &owners)).await,
            serve(previous).await,
        ];
        for door in doors {
            model(door, 'A', &router).await;
            annotation(door, 'A', &hub, "signed").await;
            devices(door, 'A', &hub, "signed").await;
        }
        assert!(access.apply(testing::previous_issued(), &testing::open));
        for door in doors {
            model(door, 'B', &router).await;
        }
        assert!(access.apply(testing::revoked(), &testing::open));
        for door in doors {
            revoked_model(door, 'B').await;
        }
        let named = testing::previous_state(router.address, Some(next.address));
        assert!(access.replace(named, &testing::open));
        for door in doors {
            annotation(door, 'A', &next, "signed").await;
            devices(door, 'A', &next, "signed").await;
        }
    }

    /// A rollback puts the previous agent back first, so this door runs beside it for a while.
    #[tokio::test]
    async fn this_door_serves_beside_an_agent_of_the_previous_release() {
        use crate::proxy_checks::testing::{self, Site, annotation, devices, model};

        let (router, hub) = (Site::start().await, Site::start().await);
        let root = tempfile::tempdir().unwrap();
        let (owners, _marker) = node(root.path(), hub.address);
        testing::previous_agent(
            UnixListener::bind(socket_path(&owners)).unwrap(),
            &format!("http://{}/router", router.address),
            "node-secret",
            Some(hub.address),
        );
        let door = serve(this_door(root.path(), &owners)).await;
        model(door, 'A', &router).await;
        annotation(door, 'A', &hub, "signed").await;
        devices(door, 'A', &hub, "signed").await;
    }

    /// The order of an agent update, with the `60f6ad36` proxy itself: the agent is replaced first and has to stay healthy
    /// beside the proxy it found, and only then the proxy is replaced too. `ORBIT_TEST_PREVIOUS_AGENT` names an
    /// `orbit-agent` built from that commit.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_PREVIOUS_AGENT"]
    async fn the_previous_releases_proxy_serves_beside_this_agent_until_it_is_replaced() {
        use std::os::fd::{AsRawFd as _, OwnedFd};

        use crate::proxy_checks::testing::{self, Site, annotation, devices, model};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let binary = std::env::var_os("ORBIT_TEST_PREVIOUS_AGENT").unwrap();
        let (router, hub) = (Site::start().await, Site::start().await);
        let slow = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        // No other proxy keeps its internet policy under this name, so the previous one finds none.
        let owners = root.path().join("orbit-test-previous-proxy");
        std::fs::create_dir(&owners).unwrap();
        for (name, body) in [
            ("owners.revision", "1"),
            ("owners.json", r#"{"revision":1,"owners":{"127.0.0.1":7}}"#),
            ("node.proof", "signed"),
        ] {
            std::fs::write(owners.join(name), body).unwrap();
        }
        let marker = std::fs::File::open(owners.join("owners.revision")).unwrap();
        marker.try_lock().unwrap();
        let policy = serde_json::json!({"revision":1,"origin":hub.address,"instances":{}});
        std::fs::write(root.path().join("egress.json"), policy.to_string()).unwrap();

        // The previous agent and its proxy, on listeners the next proxy takes over.
        let previous = testing::previous_agent(
            UnixListener::bind(socket_path(&owners)).unwrap(),
            &format!("http://{}/router", slow.local_addr().unwrap()),
            "node-secret",
            Some(hub.address),
        );
        // The door's own address may only probe readiness, so the guest has another one.
        let sockets = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.2:0").unwrap());
        let [internet, door] = sockets
            .each_ref()
            .map(|socket| socket.local_addr().unwrap());
        // `dup` leaves out CLOEXEC, so the child inherits these.
        let inherited: [OwnedFd; 2] = sockets
            .each_ref()
            .map(|socket| rustix::io::dup(socket).unwrap());
        let mut proxy = tokio::process::Command::new(binary)
            .args([
                "proxy",
                "--listen",
                &internet.to_string(),
                "--cidr",
                "127.0.0.0/8",
            ])
            .env(
                "ORBIT_PROXY_FDS",
                format!("{},{}", inherited[0].as_raw_fd(), inherited[1].as_raw_fd()),
            )
            .env("ORBIT_PROXY_SERVICES", door.to_string())
            .env("ORBIT_PROXY_OWNER_DIR", &owners)
            .env_remove("UPSTREAM_PROXY")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        drop(inherited);
        annotation(door, 'A', &hub, "signed").await;

        // An answer that outlives both replacements.
        let mut guest = tokio::net::TcpStream::connect(door).await.unwrap();
        let body = r#"{"model":"any-model"}"#;
        let request = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            testing::key('A'),
            body.len()
        );
        guest.write_all(request.as_bytes()).await.unwrap();
        let (mut answering, _) = slow.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(body.as_bytes()) {
            request.push(answering.read_u8().await.unwrap());
        }
        answering
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nfirst")
            .await
            .unwrap();

        // This agent replaces the socket, as `run` does.
        let access = Arc::new(orbit_ai_forwarder::Access::default());
        assert!(access.replace(
            testing::previous_state(router.address, None),
            &testing::open
        ));
        let checks = Checks {
            credentials: Hub,
            upstreams: Arc::clone(&access),
            origin: proxy_checks::origin(Arc::clone(&access), root.path().to_owned()),
            active: || std::future::ready(true),
        };
        let staged = root.path().join("checks");
        let listener = UnixListener::bind(&staged).unwrap();
        std::fs::rename(staged, socket_path(&owners)).unwrap();
        previous.abort();
        tokio::spawn(checks.serve(listener));
        // The health window: the previous proxy still answers every new request.
        model(door, 'A', &router).await;
        annotation(door, 'A', &hub, "signed").await;
        devices(door, 'A', &hub, "signed").await;
        assert!(proxy.try_wait().unwrap().is_none());

        // The next proxy takes the listeners, and the previous one only finishes what it has.
        let mut config = orbit_proxy::Config::new(internet, "127.0.0.0/8".parse().unwrap());
        config.owner_dir = owners;
        config.policy_dir = root.path().to_owned();
        let [_, socket] = sockets;
        socket.set_nonblocking(true).unwrap();
        let next = TcpListener::from_std(socket).unwrap();
        tokio::spawn(services(&config, None).unwrap().serve(next, |_| true));
        let pid = rustix::process::Pid::from_raw(proxy.id().unwrap() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::USR1).unwrap();
        model(door, 'A', &router).await;
        annotation(door, 'A', &hub, "signed").await;
        assert!(proxy.try_wait().unwrap().is_none(), "it still has a stream");
        answering.write_all(b"last").await.unwrap();
        drop(answering);
        let mut answer = String::new();
        guest.read_to_string(&mut answer).await.unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 200") && answer.ends_with("firstlast"),
            "{answer}"
        );
        let done = tokio::time::timeout(std::time::Duration::from_secs(10), proxy.wait()).await;
        assert!(done.expect("the previous proxy ends").unwrap().success());
    }
}
