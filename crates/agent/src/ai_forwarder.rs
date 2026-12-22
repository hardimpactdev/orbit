//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's NATS seed
//! never admits a request. The forwarder asks the Hub on every request, so a revoked credential is refused at once and
//! stays refused after a restart, a wake or a seed rotation. A credential names its container, but it is a bearer
//! secret, so each request must also match the agent-published bridge owner used by the internet proxy.

use std::{
    net::IpAddr,
    os::unix::fs::{PermissionsExt as _, chown},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use orbit_ai_forwarder::{
    BridgeState, CredentialClient, CredentialDecision, CredentialVerifier, Forwarder,
    InstanceCredential, PeerIdentity, Pending, Snapshot, TaskGuardClient, TaskGuardDecision,
    TaskGuards, follow, node_proof,
};
use orbit_proxy::identity::{self, Identity};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::watch,
};

use crate::{Config, credentials, executor::roles};

// The proxy cannot fetch or issue credentials, sign proofs, or send arbitrary
// NATS requests. Only these three operations cross the local socket.
#[derive(Serialize, Deserialize)]
enum Request {
    Verify(InstanceCredential),
    Guard {
        container: String,
        model: Option<String>,
    },
    State,
}

#[derive(Clone)]
struct Agent(PathBuf);

impl Agent {
    async fn ask<T: serde::de::DeserializeOwned>(&self, request: Request) -> Option<T> {
        let exchange = async {
            let mut socket = UnixStream::connect(&self.0).await.ok()?;
            socket
                .write_all(&serde_json::to_vec(&request).ok()?)
                .await
                .ok()?;
            socket.shutdown().await.ok()?;
            let mut bytes = Vec::new();
            socket.read_to_end(&mut bytes).await.ok()?;
            serde_json::from_slice(&bytes).ok()
        };
        tokio::time::timeout(Duration::from_secs(10), exchange)
            .await
            .ok()
            .flatten()
    }
}

impl CredentialVerifier for Agent {
    fn verify<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(async move {
            self.ask(Request::Verify(key.clone()))
                .await
                .unwrap_or(CredentialDecision::Unavailable)
        })
    }
}

impl TaskGuards for Agent {
    fn check<'a>(
        &'a self,
        container: &'a str,
        model: Option<&'a str>,
    ) -> Pending<'a, TaskGuardDecision> {
        Box::pin(async move {
            self.ask(Request::Guard {
                container: container.into(),
                model: model.map(str::to_owned),
            })
            .await
            .unwrap_or(TaskGuardDecision::Unavailable)
        })
    }
}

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
            let (models, guards): (bool, Option<Snapshot>) = agent.ask(Request::State).await?;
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
    .with_peer_identity(peer_resolver(config.owner_dir.clone())))
}

struct Checks {
    credentials: CredentialClient,
    tasks: TaskGuardClient,
    guards: watch::Receiver<Option<Snapshot>>,
    settings: roles::Settings,
}

impl Checks {
    async fn answer(&self, mut socket: UnixStream) -> anyhow::Result<()> {
        let mut bytes = Vec::new();
        (&mut socket)
            .take(64 * 1024)
            .read_to_end(&mut bytes)
            .await?;
        let answer = match serde_json::from_slice(&bytes)? {
            Request::Verify(key) => serde_json::to_vec(&self.credentials.check(&key).await)?,
            Request::Guard { container, model } => {
                serde_json::to_vec(&self.tasks.check(&container, model.as_deref()).await)?
            }
            Request::State => {
                let active = roles::ai_forwarder::enabled(&self.settings);
                serde_json::to_vec(&(active, self.guards.borrow().as_ref().filter(|_| active)))?
            }
        };
        socket.write_all(&answer).await?;
        Ok(())
    }
}

pub(crate) async fn run(
    client: async_nats::Client,
    ctx: Arc<crate::executor::Context>,
    connected: orbit_ai_forwarder::Connection,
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
    let checks = Arc::new(Checks {
        credentials: CredentialClient::new(client.clone(), &ctx.subject_prefix, &ctx.node),
        tasks: TaskGuardClient::new(client.clone(), &ctx.subject_prefix, &ctx.node),
        guards,
        settings: ctx.roles.clone(),
    });
    let serve = async {
        let slots = Arc::new(tokio::sync::Semaphore::new(512));
        loop {
            let slot = slots.clone().acquire_owned().await?;
            let (socket, _) = listener.accept().await?;
            let checks = checks.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let _ = tokio::time::timeout(Duration::from_secs(10), checks.answer(socket)).await;
            });
        }
    };
    tokio::select! {
        result = serve => result,
        result = watch_activation(client, ctx, connected, current) => result,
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
                Identity::Unknown => PeerIdentity::Unknown,
                _ => PeerIdentity::Unavailable,
            }
        })
    }
}

/// Tracks the extension state on the existing agent connection, including after offline changes.
async fn watch_activation(
    client: async_nats::Client,
    ctx: std::sync::Arc<crate::executor::Context>,
    mut connected: orbit_ai_forwarder::Connection,
    current: watch::Sender<Option<Snapshot>>,
) -> anyhow::Result<()> {
    use futures::StreamExt as _;
    use orbit_ai_forwarder::{activation_changed, activation_subject};
    use roles::ai_forwarder::Activation;

    let mut updates = client
        .subscribe(activation_changed(&ctx.subject_prefix))
        .await?;
    let topic = activation_subject(&ctx.subject_prefix, &ctx.node);
    loop {
        connected.wait_for(|(_, online)| *online).await?;
        let has_app_dev = {
            let s = ctx.roles.effective();
            crate::executor::role::installed_roles(&s.role_marks())
                .iter()
                .any(|role| role == "app-dev")
        };
        if has_app_dev {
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
            let activation: anyhow::Result<_> = tokio::select! {
                biased;
                update = connected.changed() => { update?; continue; }
                activation = sync => activation,
            };
            match activation {
                Ok(activation) => {
                    let node = ctx.clone();
                    if let Err(error) = tokio::task::spawn_blocking(move || {
                        roles::ai_forwarder::reconcile(&node, activation)
                    })
                    .await?
                    {
                        tracing::warn!(%error, "reconcile model forwarding");
                    }
                }
                Err(error) => tracing::warn!(%error, "read model forwarding state"),
            }
        } else {
            let node = ctx.clone();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                roles::ai_forwarder::reconcile(&node, Activation::Disabled)
            })
            .await?
            {
                tracing::warn!(%error, "clear model forwarding marker");
            }
        }
        let connection = connected.clone();
        let guards = async {
            if !has_app_dev || !roles::ai_forwarder::enabled(&ctx.roles) {
                return std::future::pending::<()>().await;
            }
            // A failed guard bootstrap only needs a new subscription. Do not
            // reconfigure the firewall or rewrite all guest files on retries.
            loop {
                let result = follow(
                    &client,
                    &ctx.subject_prefix,
                    &ctx.node,
                    connection.clone(),
                    current.clone(),
                )
                .await;
                current.send_replace(None);
                if let Err(error) = result {
                    tracing::warn!(%error, "guard snapshot unavailable");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        tokio::select! {
            () = guards => {}
            update = connected.changed() => update?,
            update = updates.next() => { update.context("model forwarding notifications ended")?; }
        }
        current.send_replace(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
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

        drop(marker);
        let response = request().await;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.contains("model_peer_unavailable"), "{response}");
    }
}
