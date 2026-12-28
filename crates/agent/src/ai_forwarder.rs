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
};

use anyhow::Context as _;
use orbit_ai_forwarder::{CredentialClient, Forwarder, PeerIdentity, follow_access, node_proof};
use orbit_proto::seal::SealKey;
use orbit_proxy::identity::{self, Identity};
use tokio::{
    net::UnixListener,
    sync::{Notify, watch},
};

use crate::{
    Config, credentials,
    executor::roles::{self, ai_forwarder::Activation},
    proxy_checks::{Agent, Checks},
};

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

pub(crate) fn services(config: &orbit_proxy::Config) -> anyhow::Result<Forwarder> {
    let dir = config.owner_dir.clone();
    let policies = config.policy_dir.clone();
    let agent = Agent(socket_path(&dir));
    Ok(Forwarder::new(agent.clone(), agent.clone(), move || {
        let (agent, dir, policies) = (agent.clone(), dir.clone(), policies.clone());
        Box::pin(async move {
            let proof = tokio::fs::read_to_string(dir.join("node.proof"))
                .await
                .ok()?;
            agent.bridge_state(&policies, proof).await
        })
    })?
    .with_peer_identity(peer_resolver(config.owner_dir.clone()))
    .with_devices())
}

pub(crate) async fn run(
    client: async_nats::Client,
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
        credentials: CredentialClient::new(client.clone(), &ctx.subject_prefix, &ctx.node),
        upstreams: Arc::clone(&ctx.model_access),
        origin: {
            let access = Arc::clone(&ctx.model_access);
            move || access.origin()
        },
        active: move || std::future::ready(roles::ai_forwarder::enabled(&settings)),
    };
    let open = |sealed: &str| credentials::open_text(&seal, sealed);
    tokio::select! {
        result = checks.serve(listener) => result,
        result = follow_access(&client, &ctx.subject_prefix, &ctx.node, connected.clone(), &ctx.model_access, &open) => result,
        result = direct.follow(ctx.model_access.ready(), ctx.model_forwarding.subscribe()) => result,
        result = watch_activation(&client, &ctx, connected.clone()) => result,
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

/// Keep reading activation while a single blocking worker converges the latest
/// request. A disable must take effect even if a previous Instance sync is stuck.
async fn watch_activation(
    client: &async_nats::Client,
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
        result = read_activation(client, ctx, connected, &desired) => result,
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
    client: &async_nats::Client,
    ctx: &crate::executor::Context,
    mut connected: orbit_ai_forwarder::Connection,
    desired: &watch::Sender<Activation>,
) -> anyhow::Result<()> {
    use futures::StreamExt as _;
    use orbit_ai_forwarder::{activation_changed, activation_subject};

    let mut updates = client
        .subscribe(activation_changed(&ctx.subject_prefix))
        .await?;
    let topic = activation_subject(&ctx.subject_prefix, &ctx.node);
    loop {
        connected.wait_for(|(_, online)| *online).await?;
        let activation: anyhow::Result<_> = if roles::ai_forwarder::has_app_dev(&ctx.roles) {
            let sync = async {
                client.flush().await?;
                client
                    .request(topic.clone(), Default::default())
                    .await
                    .map_or_else(
                        |error| {
                            if error.kind() == async_nats::RequestErrorKind::NoResponders {
                                Ok(Activation::Disabled)
                            } else {
                                Err(error.into())
                            }
                        },
                        |_| Ok(Activation::Enabled),
                    )
            };
            tokio::select! {
                biased;
                update = connected.changed() => { update?; continue; }
                activation = sync => activation,
            }
        } else {
            Ok(Activation::Disabled)
        };
        match activation {
            Ok(activation) => request_activation(desired, &ctx.model_forwarding, activation),
            Err(error) => tracing::warn!(%error, "read model forwarding state"),
        }
        tokio::select! {
            update = connected.changed() => update?,
            update = updates.next() => { update.context("model forwarding notifications ended")?; }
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
                    guarded: true,
                },
            ))
        }
    }

    /// An agent and its door on a node that just started, beside a Hub at `437e9493`: the recorded documents name no
    /// origin and tag the Instance as guarded. Models still go straight to the router, and the Hub's address for the other
    /// routes comes from the internet policy. A Hub that names its origin wins over that file.
    #[tokio::test]
    async fn a_cold_start_beside_the_previous_hub_keeps_direct_models_and_the_hub_routes() {
        use crate::proxy_checks::testing::{self, Site, annotation, devices, model};

        let (router, hub, next) = (
            Site::start().await,
            Site::start().await,
            Site::start().await,
        );
        let root = tempfile::tempdir().unwrap();
        let owners = root.path().join("proxy");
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

        let access = Arc::new(orbit_ai_forwarder::Access::default());
        let state = testing::previous_state(router.address);
        assert!(state.origin.is_none());
        assert!(access.replace(state, &testing::open));
        let checks = Checks {
            credentials: Hub,
            upstreams: Arc::clone(&access),
            origin: {
                let access = Arc::clone(&access);
                move || access.origin()
            },
            active: || std::future::ready(true),
        };
        tokio::spawn(checks.serve(UnixListener::bind(socket_path(&owners)).unwrap()));
        let mut config = orbit_proxy::Config::new(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.0/8".parse().unwrap(),
        );
        config.owner_dir = owners;
        config.policy_dir = root.path().to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let door = listener.local_addr().unwrap();
        tokio::spawn(services(&config).unwrap().serve(listener, |_| true));

        model(door, 'A', &router).await;
        annotation(door, 'A', &hub, "signed").await;
        devices(door, 'A', &hub, "signed").await;
        assert!(access.apply(testing::previous_issued(), &testing::open));
        model(door, 'B', &router).await;

        let mut upgraded = testing::previous_state(router.address);
        upgraded.origin = Some(next.address);
        access.replace(upgraded, &testing::open);
        annotation(door, 'A', &next, "signed").await;
    }
}
