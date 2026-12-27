//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's NATS seed
//! never admits a request. Every request is checked: against the node's own copy of the active credentials once the node
//! holds a router key ([`orbit_ai_forwarder::Access`]), by the Hub before that. So a revoked credential is refused at once
//! and stays refused after a restart, a wake or a seed rotation. A credential names its container, but it is a bearer
//! secret, so each request must also match the agent-published bridge owner used by the internet proxy.
//!
//! # Upstream
//!
//! A node with a router key sends model requests straight to the AI router. The agent holds the key in memory and gives it
//! to the services door for an admitted request only. A node without one sends them through the Hub's relay. The Hub's
//! guards apply to both.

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
    BridgeState, CredentialClient, Forwarder, PeerIdentity, Snapshot, TaskGuardClient, follow,
    follow_access, node_proof,
};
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
    let policy = config.policy_dir.join("egress.json");
    let agent = Agent(socket_path(&dir));
    Ok(Forwarder::bridge(agent.clone(), agent.clone(), move || {
        let (agent, dir, policy) = (agent.clone(), dir.clone(), policy.clone());
        Box::pin(async move {
            let (models, guards): (bool, Option<Snapshot>) = agent.state().await?;
            let proof = tokio::fs::read_to_string(dir.join("node.proof"))
                .await
                .ok()?;
            let origin = if guards.is_none() {
                let bytes = tokio::fs::read(policy).await.ok();
                bytes
                    .and_then(|b| orbit_proto::egress::Snapshot::decode(&b).ok())
                    .and_then(|s| s.origin)
            } else {
                None
            };
            Some(BridgeState {
                models,
                guards,
                origin,
                proof,
            })
        })
    })?
    .with_direct(Agent(socket_path(&config.owner_dir)))?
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
    let (current, guards) = watch::channel(None);
    let settings = ctx.roles.clone();
    let checks = Checks {
        credentials: CredentialClient::new(client.clone(), &ctx.subject_prefix, &ctx.node),
        tasks: TaskGuardClient::new(client.clone(), &ctx.subject_prefix, &ctx.node),
        upstreams: Arc::clone(&ctx.model_access),
        guards,
        active: move || std::future::ready(roles::ai_forwarder::enabled(&settings)),
    };
    let open = |sealed: &str| credentials::open_text(&seal, sealed);
    tokio::select! {
        result = checks.serve(listener) => result,
        result = follow_access(&client, &ctx.subject_prefix, &ctx.node, connected.clone(), &ctx.model_access, &open) => result,
        result = direct.follow(ctx.model_access.ready(), ctx.model_forwarding.subscribe()) => result,
        result = watch_activation(&client, &ctx, connected.clone()) => result,
        result = follow_guards(ctx.model_forwarding.subscribe(), &current, || {
            follow(&client, &ctx.subject_prefix, &ctx.node, connected.clone(), current.clone())
        }) => result,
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

/// Keep the same subscription across activation refreshes. The follower owns
/// disconnect handling, including invalidating the snapshot before resubscribing.
async fn follow_guards<F: Future<Output = anyhow::Result<()>>>(
    mut enabled: watch::Receiver<bool>,
    current: &watch::Sender<Option<Snapshot>>,
    mut subscribe: impl FnMut() -> F,
) -> anyhow::Result<()> {
    loop {
        enabled.wait_for(|active| *active).await?;
        // A change also catches a disable followed by a rapid re-enable, even
        // if both transitions coalesce. A repeated enable sends no change.
        tokio::select! {
            biased;
            changed = enabled.changed() => {
                current.send_replace(None);
                changed?;
            }
            () = async {
                let result = subscribe().await;
                current.send_replace(None);
                if let Err(error) = result {
                    tracing::warn!(%error, "guard snapshot unavailable");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            } => {}
        }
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

    fn snapshot(revision: u64) -> Snapshot {
        Snapshot {
            hub_credentials: false,
            origin: None,
            guards: orbit_ai_forwarder::Guards {
                revision,
                ..Default::default()
            },
        }
    }

    fn app_dev() -> (tempfile::TempDir, Arc<crate::executor::Context>) {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.state = dir.path().to_str().unwrap().into();
        std::fs::create_dir_all(ctx.roles.role_marks()).unwrap();
        std::fs::write(dir.path().join("roles/app-dev"), "digest").unwrap();
        (dir, Arc::new(ctx))
    }

    #[tokio::test]
    async fn guard_follower_recovers_while_reconcile_is_blocked() {
        let (dir, ctx) = app_dev();
        std::fs::write(dir.path().join("model-forwarding"), "enabled").unwrap();
        ctx.model_forwarding
            .send_replace(roles::ai_forwarder::initially_enabled(&ctx.roles));
        let (desired, request) = watch::channel(Activation::Enabled);
        let (started, blocked) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let node = ctx.clone();
        let reconcile = tokio::task::spawn_blocking(move || {
            roles::ai_forwarder::reconcile_with(
                &node,
                &request,
                |_| {
                    started.send(()).unwrap();
                    resume.recv().unwrap();
                    Ok(false)
                },
                |_| unreachable!(),
            )
        });
        blocked.await.unwrap();

        let (current, mut snapshot_rx) = watch::channel(None);
        let (connection, _) = watch::channel((1, true));
        let guards = follow_guards(ctx.model_forwarding.subscribe(), &current, || {
            let mut connected = connection.subscribe();
            let current = &current;
            async move {
                loop {
                    let revision = connected.wait_for(|(_, online)| *online).await?.0;
                    current.send_replace(Some(snapshot(revision)));
                    connected.changed().await?;
                    current.send_replace(None);
                }
            }
        });
        tokio::pin!(guards);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow_and_update().is_some());
        request_activation(&desired, &ctx.model_forwarding, Activation::Enabled);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(
            !snapshot_rx.has_changed().unwrap(),
            "activation interrupted a live subscription"
        );
        connection.send_replace((2, false));
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_none());
        connection.send_replace((3, true));
        assert!(futures::poll!(&mut guards).is_pending());
        assert_eq!(snapshot_rx.borrow().as_ref().unwrap().guards.revision, 3);
        snapshot_rx.mark_unchanged();
        release.send(()).unwrap();
        reconcile.await.unwrap().unwrap();
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(
            !snapshot_rx.has_changed().unwrap(),
            "reconcile restarted the follower"
        );
    }

    /// The Hub ends its relay once every node reports ready, so the report follows both facts and wakes the observer.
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

    #[tokio::test]
    async fn guard_follower_clears_snapshot_when_disabled() {
        let (enabled, active) = watch::channel(true);
        let (desired, _) = watch::channel(Activation::Enabled);
        let (current, snapshot_rx) = watch::channel(None);
        let (updates, _) = watch::channel(());
        let starts = std::cell::Cell::new(0);
        let guards = follow_guards(active, &current, || async {
            starts.set(starts.get() + 1);
            current.send_replace(Some(snapshot(starts.get())));
            updates.subscribe().changed().await?;
            Ok(())
        });
        tokio::pin!(guards);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_some());
        assert_eq!(updates.receiver_count(), 1);
        request_activation(&desired, &enabled, Activation::Disabled);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_none());
        assert_eq!(updates.receiver_count(), 0);

        enabled.send_replace(true);
        assert!(futures::poll!(&mut guards).is_pending());
        assert_eq!(updates.receiver_count(), 1);
        request_activation(&desired, &enabled, Activation::Disabled);
        enabled.send_replace(true);
        assert!(futures::poll!(&mut guards).is_pending());
        assert_eq!(snapshot_rx.borrow().as_ref().unwrap().guards.revision, 3);
    }

    #[tokio::test]
    async fn guard_follower_starts_on_first_enable_before_instance_sync_finishes() {
        let (_dir, ctx) = app_dev();
        let (current, snapshot_rx) = watch::channel(None);
        let guards = follow_guards(ctx.model_forwarding.subscribe(), &current, || async {
            current.send_replace(Some(snapshot(1)));
            std::future::pending().await
        });
        tokio::pin!(guards);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_none());
        let (desired, request) = watch::channel(Activation::Disabled);
        request_activation(&desired, &ctx.model_forwarding, Activation::Enabled);
        let (started, blocked) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let node = ctx.clone();
        let reconcile = tokio::task::spawn_blocking(move || {
            roles::ai_forwarder::reconcile_with(
                &node,
                &request,
                |_| Ok(true),
                |_| {
                    started.send(()).unwrap();
                    resume.recv().unwrap();
                    Ok(())
                },
            )
        });
        blocked.await.unwrap();
        assert!(roles::ai_forwarder::enabled(&ctx.roles));
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_some());
        request_activation(&desired, &ctx.model_forwarding, Activation::Disabled);
        assert!(futures::poll!(&mut guards).is_pending());
        assert!(snapshot_rx.borrow().is_none());
        release.send(()).unwrap();
        reconcile.await.unwrap().unwrap();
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
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .unwrap();
        let forwarder = Forwarder::issued(
            CredentialClient::new(client.clone(), "test", "node"),
            "proof",
            watch::channel(None).1,
            TaskGuardClient::new(client, "test", "node"),
        )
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
}
