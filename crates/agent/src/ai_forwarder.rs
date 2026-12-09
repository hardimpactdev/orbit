use std::{net::Ipv4Addr, time::Duration};

use anyhow::Context as _;
use orbit_ai_forwarder::{
    Forwarder, PORT, TaskGuardClient, connection_options, follow, node_proof,
};
use orbit_proto::subject;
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
    let (options, connection) = connection_options(seed.clone(), subject::inbox(&config.node));
    let client = options
        .connect(&config.nats_url)
        .await
        .context("connect the model forwarder to NATS")?;
    let (current, snapshot) = watch::channel(None);
    let task_guards = TaskGuardClient::new(client.clone(), &config.subject_prefix, &config.node);
    let forwarder = Forwarder::new(seed, &proof, snapshot, task_guards)?;
    tokio::select! {
        result = follow(&client, &config.subject_prefix, &config.node, connection, current) => result,
        result = forwarder.serve(listener, |ip| ip != gateway && subnet.contains(ip)) => result.map_err(Into::into),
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
