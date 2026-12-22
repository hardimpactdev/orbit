//! The root agent is the only writer of bridge ownership facts.

use std::{
    fs,
    net::{IpAddr, Ipv4Addr},
    os::unix::fs::{PermissionsExt as _, chown},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use futures::StreamExt as _;
use orbit_atomic_file::Publish;
use orbit_proxy::{Ipv4Cidr, identity::OwnerList};
use serde::Deserialize;
use serde_json::Value;

use super::{Config, Settings};
use crate::executor::{accounts, roles::instances};

/// Allow for cold Incus reads on hosts with many Instances.
const INCUS_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/run").join(user)
}

/// The subscription is the sole authority for making a revision usable. The
/// writer lock orders Incus reads. The separate session lock lets cancellation
/// revoke a revision immediately, even during a blocking inventory read.
struct Publisher {
    writer: Mutex<()>,
    session: Mutex<Option<Session>>,
    retry: tokio::sync::Notify,
}

#[derive(Default)]
struct Session {
    token: Arc<()>,
    marker: Option<fs::File>,
}

struct Subscription<'a>(&'a Publisher);

impl Subscription<'_> {
    fn changed(&self) {
        // Revoke immediately. An inventory already in progress may have sampled
        // Incus before this event, so it must not reactivate the old mapping.
        *self.0.session() = Some(Session::default());
    }
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        self.0.session().take();
    }
}

static PUBLISHER: Publisher = Publisher::new();

impl Publisher {
    const fn new() -> Self {
        Self {
            writer: Mutex::new(()),
            session: Mutex::new(None),
            retry: tokio::sync::Notify::const_new(),
        }
    }

    fn session(&self) -> std::sync::MutexGuard<'_, Option<Session>> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn subscribe(&self) -> Subscription<'_> {
        *self.session() = Some(Session::default());
        Subscription(self)
    }

    fn publish(&self, write: impl FnOnce() -> anyhow::Result<Snapshot>) -> anyhow::Result<()> {
        let _writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let token = self.session().as_mut().map(|session| {
            session.marker.take();
            Arc::clone(&session.token)
        });
        let result = write().and_then(|snapshot| {
            // A blocking read can outlive its subscription or an address change.
            if let Some(session) = self.session().as_mut()
                && token.is_some_and(|token| Arc::ptr_eq(&session.token, &token))
            {
                snapshot.marker.try_lock()?;
                session.marker = Some(snapshot.marker);
            }
            if snapshot.awaiting_address {
                self.retry.notify_one();
            }
            Ok(())
        });
        if result.is_err() {
            self.retry.notify_one();
        }
        result
    }

    /// One delayed re-read per failed or incomplete inventory, coalescing
    /// concurrent executor requests. A complete inventory needs no timer.
    async fn retry_due(&self) {
        self.retry.notified().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

struct Snapshot {
    marker: fs::File,
    awaiting_address: bool,
}

/// Subscribe before taking the first snapshot, including after an Incus restart.
pub(crate) async fn follow(settings: Arc<Settings>) {
    if let Err(error) = subscription(&settings).await {
        tracing::warn!(%error, "lost proxy owner subscription");
    }
}

async fn subscription(settings: &Arc<Settings>) -> anyhow::Result<()> {
    let stream = tokio::net::UnixStream::connect(orbit_incus::DEFAULT_SOCKET).await?;
    let (mut events, _) = tokio_websockets::ClientBuilder::new()
        .uri("ws://incus/1.0/events?type=lifecycle&all-projects=true")?
        .connect_on(stream)
        .await?;
    let subscription = PUBLISHER.subscribe();
    let changed = tokio::sync::Notify::new();
    let monitor = async {
        while let Some(event) = events.next().await {
            let message = event?;
            if message.is_text() || message.is_binary() {
                let event: Value = serde_json::from_slice(message.as_payload())?;
                if matches!(
                    event["metadata"]["action"].as_str(),
                    Some(
                        "instance-created"
                            | "instance-deleted"
                            | "instance-started"
                            | "instance-stopped"
                            | "instance-shutdown"
                            | "instance-restarted"
                            | "instance-renamed"
                            | "instance-restored"
                    )
                ) {
                    subscription.changed();
                    changed.notify_one();
                }
            }
        }
        anyhow::bail!("Incus lifecycle stream closed")
    };
    // Keep reading the stream during inventory so a disconnect drops the
    // session without waiting for the blocking read to finish.
    let updates = PUBLISHER.updates(&changed, || async {
        let settings = Arc::clone(settings);
        tokio::task::spawn_blocking(move || refresh(&settings)).await?;
        Ok(())
    });
    tokio::select! {
        result = monitor => result,
        result = updates => result,
    }
}

impl Publisher {
    async fn updates<F: Future<Output = anyhow::Result<()>>>(
        &self,
        changed: &tokio::sync::Notify,
        mut update: impl FnMut() -> F,
    ) -> anyhow::Result<()> {
        loop {
            update().await?;
            tokio::select! {
                () = changed.notified() => {},
                () = self.retry_due() => {},
            }
        }
    }
}

/// Refresh after local power changes and orders, including partial failures.
pub(crate) fn refresh(settings: &Settings) {
    if let Err(error) = try_refresh(settings) {
        tracing::warn!(%error, "refresh proxy owners");
    }
}

fn try_refresh(settings: &Settings) -> anyhow::Result<()> {
    if !Path::new("/etc/systemd/system")
        .join(super::unit(settings))
        .exists()
    {
        return Ok(());
    }
    let cfg = Config::from_settings(settings);
    publish(&cfg, || {
        let deadline = Instant::now() + INCUS_READ_TIMEOUT;
        let address = orbit_incus::Inner::node(None)
            .and_then(|client| client.network_address(&instances::bridge(settings), deadline))
            .map_err(|e| anyhow::anyhow!("{}", e.detail))?
            .context("missing Instance bridge address")?;
        let (gateway, _) = address.split_once('/').context("missing bridge prefix")?;
        Owners::read(&cfg, gateway.parse()?, address.parse()?)
    })
}

pub(super) fn converge(cfg: &Config, gateway: &str, cidr: &str) -> Result<(), String> {
    publish(cfg, || Owners::read(cfg, gateway.parse()?, cidr.parse()?))
        .map_err(|e| format!("instance.host_unavailable: publish proxy owners: {e}"))
}

fn publish(cfg: &Config, read: impl FnOnce() -> anyhow::Result<Owners>) -> anyhow::Result<()> {
    PUBLISHER.publish(|| {
        let dir = directory(&cfg.user);
        let gid = accounts::gid(&cfg.user).map_err(anyhow::Error::msg)?;
        let policy = crate::egress_policy::directory(&cfg.user);
        fs::create_dir_all(&policy)?;
        chown(&policy, Some(0), Some(gid))?;
        fs::set_permissions(&policy, fs::Permissions::from_mode(0o750))?;
        let snapshot = replace(&dir, (0, gid), read)?;
        crate::ai_forwarder::prepare(&dir, gid)?;
        Ok(snapshot)
    })
}

fn replace(
    dir: &Path,
    (uid, gid): (u32, u32),
    read: impl FnOnce() -> anyhow::Result<Owners>,
) -> anyhow::Result<Snapshot> {
    fs::create_dir_all(dir)?;
    chown(dir, Some(uid), Some(gid))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750))?;
    let file = Publish::new(0o640).owner(uid, gid);
    let path = dir.join("owners.json");
    let marker = dir.join("owners.revision");
    let previous = match fs::read_to_string(&marker) {
        Ok(value) => value.parse::<u64>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<OwnerList>(&bytes)?.revision,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        },
        Err(e) => return Err(e.into()),
    };
    let revision = previous
        .checked_add(1)
        .context("owner revision exhausted")?;
    // Invalidate before inventory so an interrupted read cannot authorize a stale owner.
    if let Err(error) = file.write(&marker, revision.to_string().as_bytes()) {
        // Even when /run is full we can unlink a snapshot that is no longer safe.
        if path.exists() {
            fs::remove_file(&path)?;
        }
        return Err(error.into());
    }
    let owners = read()?;
    let list = OwnerList::from_claims(revision, owners.claims);
    file.write(&path, &serde_json::to_vec(&list)?)?;
    Ok(Snapshot {
        marker: fs::File::open(marker)?,
        awaiting_address: owners.awaiting_address,
    })
}

#[derive(Deserialize)]
struct Container {
    status: String,
    project: String,
    name: String,
    #[serde(default)]
    state: Value,
}

#[derive(Default)]
struct Owners {
    awaiting_address: bool,
    claims: Vec<(Ipv4Addr, Option<u64>)>,
}

impl Owners {
    fn read(cfg: &Config, gateway: Ipv4Addr, subnet: Ipv4Cidr) -> anyhow::Result<Self> {
        Self::read_from(&orbit_incus::Local::default(), cfg, gateway, subnet)
    }

    fn read_from(
        client: &orbit_incus::Local,
        cfg: &Config,
        gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> anyhow::Result<Self> {
        // Keep frozen owners because the subscription does not refresh on thaw.
        let listed: Vec<Container> = client
            .query(
                "/1.0/instances?all-projects=true&recursion=2&filter=status%20ne%20Stopped",
                Instant::now() + INCUS_READ_TIMEOUT,
            )
            .map_err(|error| anyhow::anyhow!("{}", error.detail))?;
        Ok(Self::inventory(listed, &cfg.projects, gateway, subnet))
    }

    fn inventory(
        listed: Vec<Container>,
        projects: &[String],
        gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> Self {
        let mut owners = Self::default();
        for container in listed {
            let id = instances::container_instance(&container.name)
                .filter(|_| projects.contains(&container.project));
            let mut addresses: Vec<Ipv4Addr> = container.state["network"]
                .as_object()
                .into_iter()
                .flat_map(|interfaces| interfaces.values())
                .filter_map(|interface| interface["addresses"].as_array())
                .flatten()
                .filter(|address| address["family"] == "inet")
                .filter_map(|address| address["address"].as_str()?.parse().ok())
                .filter(|&address| address != gateway && subnet.contains(IpAddr::V4(address)))
                .collect();
            if id.is_some() && container.status == "Running" && addresses.is_empty() {
                owners.awaiting_address = true;
            }
            addresses.sort_unstable();
            addresses.dedup();
            owners
                .claims
                .extend(addresses.into_iter().map(|address| (address, id)));
        }
        owners
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proxy::identity::{Identity, resolve};
    use serde_json::json;
    use std::os::unix::fs::MetadataExt as _;

    fn test_owner() -> (u32, u32) {
        (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        )
    }

    fn inventory(entries: &[(&str, &[&str])]) -> Owners {
        let containers = entries
            .iter()
            .map(|(name, addresses)| {
                let addresses: Vec<_> = addresses
                    .iter()
                    .map(|ip| json!({"family": "inet", "address":ip}))
                    .collect();
                Container {
                    status: "Running".into(),
                    project: "orbit-instances".into(),
                    name: name.to_string(),
                    state: json!({"network":{"eth0":{"addresses":addresses}}}),
                }
            })
            .collect();
        Owners::inventory(
            containers,
            &["orbit-instances".into()],
            "10.1.0.1".parse().unwrap(),
            "10.1.0.0/24".parse().unwrap(),
        )
    }

    #[test]
    fn proxy_identity_queries_non_stopped_instances_and_keeps_frozen_owners() {
        let fake = orbit_incus::fake::Fake::new();
        let cfg = Config::from_settings(&crate::executor::roles::tests::settings("orbit-test"));
        let target = "/1.0/instances?all-projects=true&recursion=2&filter=status%20ne%20Stopped";
        let running = Ipv4Addr::new(10, 1, 0, 4);
        let frozen = Ipv4Addr::new(10, 1, 0, 5);
        let container = |name: &str, status: &str, ip: Ipv4Addr| {
            json!({
                "project": "orbit-test-instances", "name": name, "status": status,
                "state": {"network": {"eth0": {"addresses": [{"family": "inet", "address": ip}]}}}
            })
        };
        fake.insert(
            target,
            json!([
                container("instance-7", "Running", running),
                container("instance-8", "Frozen", frozen),
                {"project": "orbit-test-instances", "name": "instance-9", "status": "Running"}
            ]),
        );

        let owners = Owners::read_from(
            &orbit_incus::Local::at(&fake.socket()),
            &cfg,
            "10.1.0.1".parse().unwrap(),
            "10.1.0.0/24".parse().unwrap(),
        )
        .unwrap();
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "GET");
        assert_eq!(calls[0].target, target);
        assert!(owners.awaiting_address);
        let list = OwnerList::from_claims(1, owners.claims);
        assert_eq!(list.owners, [(running, 7), (frozen, 8)].into());
    }

    #[test]
    fn proxy_identity_owner_list_written_atomically_with_mode_0640() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owners.json");
        replace(dir.path(), test_owner(), || Ok(Owners::default())).unwrap();
        let first = fs::File::open(&path).unwrap();
        replace(dir.path(), test_owner(), || {
            Ok(inventory(&[("instance-7", &["10.1.0.4"])]))
        })
        .unwrap();
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o640);
        assert_eq!((meta.uid(), meta.gid()), test_owner());
        assert_eq!(fs::metadata(dir.path()).unwrap().mode() & 0o777, 0o750);
        assert_ne!(meta.ino(), first.metadata().unwrap().ino());
        let old: OwnerList = serde_json::from_reader(first).unwrap();
        let new: OwnerList = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(old.owners.is_empty() && new.revision > old.revision);
        assert_eq!(new.owners.len(), 1);
    }

    #[tokio::test]
    async fn proxy_identity_owner_list_follows_instance_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Publisher::new();
        let _subscription = publisher.subscribe();
        let publish = |entries: &[(&str, &[&str])]| {
            publisher
                .publish(|| replace(dir.path(), test_owner(), || Ok(inventory(entries))))
                .unwrap()
        };
        publish(&[("instance-7", &["10.1.0.4", "10.1.0.1", "127.0.0.1"])]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        for ip in ["10.1.0.1", "127.0.0.1"] {
            assert_eq!(
                resolve(dir.path(), ip.parse().unwrap()).await,
                Identity::Unknown
            );
        }
        publish(&[("instance-7", &[])]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
        publish(&[("instance-7", &["10.1.0.4"]), ("instance-8", &["10.1.0.4"])]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
        publish(&[("instance-8", &["10.1.0.4"])]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(8));
        publish(&[]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
    }

    #[tokio::test]
    async fn proxy_identity_reconnect_requires_a_fresh_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Publisher::new();
        let publish = |name| {
            publisher
                .publish(|| {
                    replace(dir.path(), test_owner(), || {
                        Ok(inventory(&[(name, &["10.1.0.4"])]))
                    })
                })
                .unwrap();
        };
        let session = publisher.subscribe();
        publish("instance-7");
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        drop(session);
        assert!(dir.path().join("owners.json").exists());
        assert!(dir.path().join("owners.revision").exists());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        publish("instance-7");
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);

        // A blocking executor read spans reconnection. Its result cannot
        // acquire the new session's lock even when it finishes successfully.
        let mut session = Some(publisher.subscribe());
        publisher
            .publish(|| {
                replace(dir.path(), test_owner(), || {
                    drop(session.take());
                    session = Some(publisher.subscribe());
                    Ok(inventory(&[("instance-7", &["10.1.0.4"])]))
                })
            })
            .unwrap();
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        publish("instance-8");
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(8));
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_start_retries_until_dhcp_without_another_event() {
        let dir = tempfile::tempdir().unwrap();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Publisher::new();
        let session = publisher.subscribe();
        let changed = tokio::sync::Notify::new();
        let reads = std::cell::Cell::new(0);
        let updates = publisher.updates(&changed, || async {
            reads.set(reads.get() + 1);
            let owners = match reads.get() {
                1 => inventory(&[]),
                2 => inventory(&[("instance-7", &[])]),
                3 => inventory(&[("instance-7", &["10.1.0.4"])]),
                _ => panic!("a complete inventory should stay idle"),
            };
            publisher.publish(|| replace(dir.path(), test_owner(), || Ok(owners)))
        });
        tokio::pin!(updates);
        assert!(futures::poll!(&mut updates).is_pending());
        session.changed();
        changed.notify_one();
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(futures::poll!(&mut updates).is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_failed_executor_read_recovers_on_idle_stream() {
        let dir = tempfile::tempdir().unwrap();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Publisher::new();
        let _session = publisher.subscribe();
        let changed = tokio::sync::Notify::new();
        let updates = publisher.updates(&changed, || async {
            publisher.publish(|| {
                replace(dir.path(), test_owner(), || {
                    Ok(inventory(&[("instance-7", &["10.1.0.4"])]))
                })
            })
        });
        tokio::pin!(updates);
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        assert!(
            publisher
                .publish(|| replace(dir.path(), test_owner(), || anyhow::bail!("Incus down")))
                .is_err()
        );
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        assert!(futures::poll!(&mut updates).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
    }
}
