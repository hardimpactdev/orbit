use std::{net::Ipv4Addr, time::Duration};

use anyhow::Context as _;
use orbit_ai_forwarder::{Forwarder, PORT, connection_options, follow, node_proof};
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
    let forwarder = Forwarder::new(seed, &proof, snapshot)?;
    tokio::select! {
        result = follow(&client, &config.subject_prefix, &config.node, connection, current) => result,
        result = forwarder.serve(listener, |ip| ip != gateway && subnet.contains(ip)) => result.map_err(Into::into),
    }
}
