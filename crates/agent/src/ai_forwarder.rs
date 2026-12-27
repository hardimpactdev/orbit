//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's own key
//! never admits a request. The agent keeps the digests of its own Instances' active credentials in memory
//! ([`orbit_ai_forwarder::Access`]) and the forwarder asks it on every request, so requests keep working while the Hub is
//! away. The Hub sends every change at once, and a destroy on this node ends a credential without the Hub. A credential
//! names its container, but it is a bearer secret, so each request must also match the agent-published bridge owner used
//! by the internet proxy.
//!
//! # Upstreams
//!
//! Model requests go straight to the AI router with the node's own key, which stays in the memory of the agent and the
//! proxy. Annotation requests go to the Hub with the node's proof.

use std::{
    net::IpAddr,
    os::unix::fs::{PermissionsExt as _, chown},
    path::{Path, PathBuf},
    sync::Arc,
};

use orbit_agent::bus::Bus;
use orbit_ai_forwarder::{BridgeState, Forwarder, PeerIdentity};
use orbit_proto::node_key::forwarder_proof;
use orbit_proxy::identity::{self, Identity};
use tokio::{net::UnixListener, sync::watch};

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
    let key = credentials::node_key(&config.node_key)?;
    let proof = forwarder_proof(&key, &config.subject_prefix, &config.node);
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
    Ok(Forwarder::new(agent.clone(), move || {
        let (agent, dir, policy) = (agent.clone(), dir.clone(), policy.clone());
        Box::pin(async move {
            let state = agent.state().await?;
            let proof = tokio::fs::read_to_string(dir.join("node.proof"))
                .await
                .ok()?;
            // The internet policy on disk names the Hub too, before the agent heard from it.
            let origin = if state.origin.is_none() {
                let bytes = tokio::fs::read(policy).await.ok();
                bytes
                    .and_then(|b| serde_json::from_slice::<orbit_proto::egress::Snapshot>(&b).ok())
                    .and_then(|s| s.origin)
            } else {
                state.origin
            };
            Some(BridgeState {
                models: state.models,
                router: state.router,
                origin,
                proof,
            })
        })
    })?
    .with_peer_identity(peer_resolver(config.owner_dir.clone()))
    .with_devices())
}

pub(crate) async fn run(bus: Bus, ctx: Arc<crate::executor::Context>) -> anyhow::Result<()> {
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
        credentials: Arc::clone(&ctx.model_access),
        access: Arc::clone(&ctx.model_access),
        active: move || std::future::ready(roles::ai_forwarder::enabled(&settings)),
    };
    tokio::select! {
        result = checks.serve(listener) => result,
        result = apply_activation(&bus, &ctx) => result,
        () = crate::model_access::follow(&bus, &ctx.model_access) => anyhow::bail!("the model access follower ended"),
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

/// Converge the node and its containers after every snapshot that says something new, and when the Hub can be reached again:
/// what the last round asked it may have got no answer. A single blocking worker takes the latest one. The door itself reads
/// the access state, so a disable takes effect even if a previous Instance sync is stuck.
async fn apply_activation(bus: &Bus, ctx: &Arc<crate::executor::Context>) -> anyhow::Result<()> {
    let (mut models, mut again) = (ctx.model_access.models(), bus.again());
    // A snapshot can precede this subscription.
    models.mark_changed();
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
    let read = async {
        loop {
            tokio::select! {
                changed = models.changed() => changed?,
                () = again.wait() => {}
            }
            if let Some(serves) = *models.borrow_and_update() {
                desired.send_replace(if serves {
                    Activation::Enabled
                } else {
                    Activation::Disabled
                });
            }
        }
    };
    tokio::select! {
        result = reconcile => result,
        result = read => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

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
        let access = Arc::new(orbit_ai_forwarder::Access::default());
        let forwarder = Forwarder::new(Arc::clone(&access), || {
            Box::pin(std::future::ready(Some(BridgeState {
                models: true,
                router: None,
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

        drop(marker);
        let response = request().await;
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        assert!(response.contains("model_peer_unavailable"), "{response}");
    }
}
