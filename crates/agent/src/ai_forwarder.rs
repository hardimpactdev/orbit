//! The Linux node's `:8319` model forwarder on the Instance bridge.
//!
//! # Identity
//!
//! A container holds a random AI Router credential the Hub issued for its Instance and records; the node's NATS seed
//! never admits a request. The forwarder asks the Hub on every request, so a revoked credential is refused at once and
//! stays refused after a restart, a wake or a seed rotation. A credential names its container, but it is a bearer
//! secret, so the forwarder also binds every request to the container that holds the bridge peer address in live
//! Incus state ([`Owners`]) and admits it only when the credential names that same container (`403
//! model_key_mismatch`). A peer address no live
//! container holds, or that two containers claim, is refused. A remembered owner is checked against Incus again before
//! each use, so a container that receives the address of a destroyed one never inherits the old container's identity.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use orbit_ai_forwarder::{
    CredentialClient, Forwarder, PORT, PeerIdentity, PermissionRefresh, TaskGuardClient,
    connection_options, follow, node_proof,
};
use orbit_proto::subject;
use serde_json::Value;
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
        .with_peer_identity(peer_resolver(Owners::new(Incus, subnet, gateway)));
    tokio::select! {
        result = follow(&client, &config.subject_prefix, &config.node, connection, current) => result,
        result = forwarder.serve(listener, |ip| ip != gateway && subnet.contains(ip)) => result.map_err(Into::into),
    }
}

fn peer_resolver<I: Inventory + Send + Sync + 'static>(
    owners: Owners<I>,
) -> impl Fn(IpAddr) -> orbit_ai_forwarder::PeerLookup {
    let owners = Arc::new(owners);
    move |peer| {
        let owners = Arc::clone(&owners);
        Box::pin(async move {
            let IpAddr::V4(peer) = peer else {
                return PeerIdentity::Unknown;
            };
            tokio::task::spawn_blocking(move || owners.identify(peer))
                .await
                .unwrap_or(PeerIdentity::Unavailable)
        })
    }
}

/// How long one Incus read for a peer's owner may take.
const OWNER_LOOKUP_LIMIT: Duration = Duration::from_secs(5);

/// A container as Incus names it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Holder {
    project: String,
    name: String,
}

/// Reads containers' live bridge addresses.
trait Inventory: Send + Sync + 'static {
    /// Every container's addresses on the node.
    fn all(&self) -> Result<Vec<(Holder, Value)>, String>;
    /// One container's `network` state, or `None` when that container no longer exists.
    fn one(&self, holder: &Holder) -> Result<Option<Value>, String>;
}

/// The node's own Incus.
struct Incus;

impl Inventory for Incus {
    fn all(&self) -> Result<Vec<(Holder, Value)>, String> {
        let listed: Vec<Value> = orbit_incus::Local::default()
            .query(
                "/1.0/instances?all-projects=true&recursion=2",
                Instant::now() + OWNER_LOOKUP_LIMIT,
            )
            .map_err(|error| error.detail)?;
        Ok(listed
            .into_iter()
            .filter_map(|mut instance| {
                let holder = Holder {
                    project: instance["project"].as_str()?.to_owned(),
                    name: instance["name"].as_str()?.to_owned(),
                };
                Some((holder, instance["state"]["network"].take()))
            })
            .collect())
    }

    fn one(&self, holder: &Holder) -> Result<Option<Value>, String> {
        let plain = |text: &str| {
            !text.is_empty()
                && text
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        };
        if !plain(&holder.project) || !plain(&holder.name) {
            return Ok(None);
        }
        let path = format!(
            "/1.0/instances/{}/state?project={}",
            holder.name, holder.project
        );
        orbit_incus::Local::default()
            .query_optional::<Value>(&path, Instant::now() + OWNER_LOOKUP_LIMIT)
            .map(|state| state.map(|mut state| state["network"].take()))
            .map_err(|error| error.detail)
    }
}

/// Which live container holds each bridge address.
struct Owners<I> {
    inventory: I,
    subnet: orbit_proxy::Ipv4Cidr,
    gateway: Ipv4Addr,
    /// Owners seen at the last full read. A remembered owner is only a hint and is checked again before each use.
    known: Mutex<HashMap<Ipv4Addr, Holder>>,
}

impl<I: Inventory> Owners<I> {
    fn new(inventory: I, subnet: orbit_proxy::Ipv4Cidr, gateway: Ipv4Addr) -> Self {
        Self {
            inventory,
            subnet,
            gateway,
            known: Mutex::new(HashMap::new()),
        }
    }

    /// The container that holds `peer` now.
    fn identify(&self, peer: Ipv4Addr) -> PeerIdentity {
        let remembered = self
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&peer)
            .cloned();
        if let Some(holder) = remembered {
            match self.inventory.one(&holder) {
                Ok(Some(network)) if self.addresses(&network).contains(&peer) => {
                    return PeerIdentity::Container(holder.name);
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "read a model client's container");
                    return PeerIdentity::Unavailable;
                }
            }
        }
        let listed = match self.inventory.all() {
            Ok(listed) => listed,
            Err(error) => {
                tracing::warn!(%error, "read the node's containers for model clients");
                return PeerIdentity::Unavailable;
            }
        };
        let owners = self.owners(listed);
        let identity = owners.get(&peer).map_or(PeerIdentity::Unknown, |holder| {
            PeerIdentity::Container(holder.name.clone())
        });
        *self
            .known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = owners;
        identity
    }

    /// Each bridge address exactly one container holds. An address two containers claim belongs to neither.
    fn owners(&self, listed: Vec<(Holder, Value)>) -> HashMap<Ipv4Addr, Holder> {
        let mut owners = HashMap::new();
        let mut claimed = std::collections::HashSet::new();
        for (holder, network) in listed {
            for address in self.addresses(&network) {
                if !claimed.insert(address) {
                    owners.remove(&address);
                } else {
                    owners.insert(address, holder.clone());
                }
            }
        }
        owners
    }

    /// The bridge IPv4 addresses in a container's `network` state, other than the gateway's.
    fn addresses(&self, network: &Value) -> Vec<Ipv4Addr> {
        let Some(interfaces) = network.as_object() else {
            return Vec::new();
        };
        let mut found: Vec<Ipv4Addr> = interfaces
            .values()
            .filter_map(|interface| interface["addresses"].as_array())
            .flatten()
            .filter(|address| address["family"] == "inet")
            .filter_map(|address| address["address"].as_str()?.parse().ok())
            .filter(|&address: &Ipv4Addr| {
                address != self.gateway && self.subnet.contains(IpAddr::V4(address))
            })
            .collect();
        found.sort_unstable();
        found.dedup();
        found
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;

    /// A fake Incus whose containers and addresses a test changes between requests.
    #[derive(Default)]
    struct Fake {
        containers: Mutex<Vec<(Holder, Vec<&'static str>)>>,
        down: std::sync::atomic::AtomicBool,
        full_reads: AtomicUsize,
    }

    fn holder(name: &str) -> Holder {
        Holder {
            project: "orbit-dev".into(),
            name: name.into(),
        }
    }

    fn network(addresses: &[&str]) -> Value {
        let inet: Vec<Value> = addresses
            .iter()
            .map(|address| json!({"family": "inet", "address": address, "netmask": "24"}))
            .collect();
        json!({
            "eth0": {"addresses": inet, "host_name": "veth1"},
            "lo": {"addresses": [{"family": "inet", "address": "127.0.0.1"}]},
        })
    }

    impl Fake {
        fn run(&self, name: &str, addresses: &[&'static str]) {
            let mut containers = self.containers.lock().unwrap();
            containers.retain(|(held, _)| held.name != name);
            containers.push((holder(name), addresses.to_vec()));
        }

        fn destroy(&self, name: &str) {
            self.containers
                .lock()
                .unwrap()
                .retain(|(held, _)| held.name != name);
        }
    }

    impl Inventory for Arc<Fake> {
        fn all(&self) -> Result<Vec<(Holder, Value)>, String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("incus is down".into());
            }
            self.full_reads.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .containers
                .lock()
                .unwrap()
                .iter()
                .map(|(held, addresses)| (held.clone(), network(addresses)))
                .collect())
        }

        fn one(&self, wanted: &Holder) -> Result<Option<Value>, String> {
            if self.down.load(Ordering::SeqCst) {
                return Err("incus is down".into());
            }
            Ok(self
                .containers
                .lock()
                .unwrap()
                .iter()
                .find(|(held, _)| held == wanted)
                .map(|(_, addresses)| network(addresses)))
        }
    }

    fn owners() -> (Arc<Fake>, Owners<Arc<Fake>>) {
        let fake = Arc::new(Fake::default());
        let subnet = "10.253.0.1/24".parse().expect("subnet");
        let owners = Owners::new(Arc::clone(&fake), subnet, Ipv4Addr::new(10, 253, 0, 1));
        (fake, owners)
    }

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().expect("address")
    }

    fn container(name: &str) -> PeerIdentity {
        PeerIdentity::Container(name.into())
    }

    #[tokio::test]
    async fn annotation_door_refuses_a_peer_that_does_not_own_the_credential() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let fake = Arc::new(Fake::default());
        fake.run("instance-2", &["127.0.0.1"]);
        let owners = Owners::new(fake, "127.0.0.0/24".parse().unwrap(), ip("127.0.0.254"));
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
        .with_peer_identity(peer_resolver(owners));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(forwarder.serve(listener, |_| true));
        let mut guest = tokio::net::TcpStream::connect(address).await.unwrap();
        guest.write_all(b"GET /api/v1/annotations HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer instance-1.credential\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        guest.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
        assert!(response.contains("model_key_mismatch"), "{response}");
    }

    /// An unrestricted development Instance and a guarded task Instance each resolve to themselves, so each is admitted
    /// with its own placeholder (the model guard is applied afterwards and is unchanged).
    #[test]
    fn each_live_container_resolves_to_itself() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        fake.run("instance-8", &["10.253.0.18"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        assert_eq!(owners.identify(ip("10.253.0.18")), container("instance-8"));
    }

    /// A remembered owner is checked with a single-container read; the full list is read again only when it fails.
    #[test]
    fn a_remembered_owner_is_checked_without_reading_every_container() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        assert_eq!(fake.full_reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_address_no_live_container_holds_is_unknown() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.99")), PeerIdentity::Unknown);
        // The gateway and addresses outside the bridge belong to no container even when one lists them.
        fake.run("instance-9", &["10.253.0.1", "192.168.1.5"]);
        assert_eq!(owners.identify(ip("10.253.0.1")), PeerIdentity::Unknown);
        assert_eq!(owners.identify(ip("192.168.1.5")), PeerIdentity::Unknown);
    }

    #[test]
    fn a_destroyed_containers_address_is_not_inherited_by_its_next_holder() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));

        fake.destroy("instance-7");
        assert_eq!(owners.identify(ip("10.253.0.17")), PeerIdentity::Unknown);

        fake.run("instance-7", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        fake.destroy("instance-7");
        fake.run("instance-8", &["10.253.0.17"]);
        // The remembered owner no longer holds the address, so instance-7's placeholder no longer fits this peer.
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-8"));
    }

    #[test]
    fn a_running_container_that_moved_to_another_address_loses_the_old_one() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        fake.run("instance-7", &["10.253.0.27"]);
        fake.run("instance-8", &["10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-8"));
        assert_eq!(owners.identify(ip("10.253.0.27")), container("instance-7"));
    }

    #[test]
    fn an_address_two_containers_claim_belongs_to_neither() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        fake.run("instance-8", &["10.253.0.18", "10.253.0.17"]);
        assert_eq!(owners.identify(ip("10.253.0.17")), PeerIdentity::Unknown);
        assert_eq!(owners.identify(ip("10.253.0.18")), container("instance-8"));
    }

    #[test]
    fn unreadable_container_state_is_unavailable_not_admitted() {
        let (fake, owners) = owners();
        fake.run("instance-7", &["10.253.0.17"]);
        fake.down.store(true, Ordering::SeqCst);
        assert_eq!(
            owners.identify(ip("10.253.0.17")),
            PeerIdentity::Unavailable
        );
        fake.down.store(false, Ordering::SeqCst);
        assert_eq!(owners.identify(ip("10.253.0.17")), container("instance-7"));
        fake.down.store(true, Ordering::SeqCst);
        assert_eq!(
            owners.identify(ip("10.253.0.17")),
            PeerIdentity::Unavailable
        );
    }

    #[test]
    fn stopped_containers_without_network_state_hold_nothing() {
        let (_, owners) = owners();
        assert!(owners.addresses(&Value::Null).is_empty());
        assert!(
            owners
                .addresses(&json!({"eth0": {"addresses": null}}))
                .is_empty()
        );
        let listed = vec![(holder("instance-7"), Value::Null)];
        assert!(owners.owners(listed).is_empty());
    }
}
