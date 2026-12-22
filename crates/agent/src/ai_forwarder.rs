//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's NATS seed
//! never admits a request. The forwarder asks the Hub on every request, so a revoked credential is refused at once and
//! stays refused after a restart, a wake or a seed rotation. A credential names its container, but it is a bearer
//! secret, so each request must also match the agent-published bridge owner used by the internet proxy.

use std::{
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use orbit_ai_forwarder::{
    CredentialClient, Forwarder, PORT, PeerIdentity, PermissionRefresh, TaskGuardClient,
    connection_options, follow, node_proof,
};
use orbit_proto::subject;
use orbit_proxy::identity::{self, Identity};
use tokio::{net::TcpListener, sync::watch};

use crate::{Config, credentials, executor::roles};

pub(crate) async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    config.validate()?;
    let bridge = roles::instances::bridge(&config.roles);
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let incus =
        orbit_incus::Inner::node(None).map_err(|error| anyhow::anyhow!("{}", error.detail))?;
    let address = incus
        .network_address(&bridge, deadline)
        .map_err(|error| anyhow::anyhow!("{}", error.detail))?
        .context("the Instance bridge has no address")?;
    let (gateway, _) = address
        .split_once('/')
        .context("the Instance bridge has no prefix")?;
    let gateway: Ipv4Addr = gateway
        .parse()
        .context("the Instance bridge must be IPv4")?;
    let subnet: orbit_proxy::Ipv4Cidr = address.parse()?;
    let listener = TcpListener::bind((gateway, PORT))
        .await
        .context("bind the model forwarder to the Instance bridge")?;

    let seed = credentials::nats_seed(&config.nats_credentials)?;
    let proof = node_proof(
        &nkeys::KeyPair::from_seed(&seed)?,
        &config.subject_prefix,
        &config.node,
    )?;
    // The seed authenticates the node to NATS and signs its proof; it never admits a container.
    let refresh = Arc::<PermissionRefresh>::default();
    let (options, connection) =
        connection_options(seed, subject::inbox(&config.node), Arc::clone(&refresh));
    let client = options
        .connect(&config.nats_url)
        .await
        .context("connect the model forwarder to NATS")?;
    refresh.attach(&client);
    let (current, snapshot) = watch::channel(None);
    let task_guards = TaskGuardClient::new(client.clone(), &config.subject_prefix, &config.node);
    let credentials = CredentialClient::new(client.clone(), &config.subject_prefix, &config.node);
    let forwarder = Forwarder::issued(credentials, &proof, snapshot, task_guards)?
        .with_peer_identity(peer_resolver(roles::egress::owners::directory(
            &roles::egress::user(&config.roles),
        )));
    tokio::select! {
        result = follow(&client, &config.subject_prefix, &config.node, connection, current) => result,
        result = forwarder.serve(listener, |ip| ip != gateway && subnet.contains(ip)) => result.map_err(Into::into),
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
pub(crate) async fn watch_activation(
    client: async_nats::Client,
    ctx: std::sync::Arc<crate::executor::Context>,
    mut connected: orbit_ai_forwarder::Connection,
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
        tokio::select! {
            update = connected.changed() => update?,
            update = updates.next() => { update.context("model forwarding notifications ended")?; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
