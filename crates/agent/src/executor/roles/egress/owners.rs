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

pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/run").join(user)
}

/// Subscribe before taking the first snapshot, including after an Incus restart.
/// This also covers changes outside the order executor (autostart, shutdown, OOM).
pub(crate) async fn follow(settings: Arc<Settings>) {
    if let Err(error) = subscription(&settings).await {
        tracing::warn!(%error, "lost proxy owner subscription");
        // Incus may have changed ownership while disconnected. Leave the revision
        // in place for the next writer, but withdraw the last successful snapshot.
        let path = directory(&super::user(&settings)).join("owners.json");
        if let Err(error) = tokio::fs::remove_file(path).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "withdraw proxy owners");
        }
    }
}

async fn subscription(settings: &Arc<Settings>) -> anyhow::Result<()> {
    let stream = tokio::net::UnixStream::connect(orbit_incus::DEFAULT_SOCKET).await?;
    let (mut events, _) = tokio_websockets::ClientBuilder::new()
        .uri("ws://incus/1.0/events?type=lifecycle&all-projects=true")?
        .connect_on(stream)
        .await?;
    let update = || {
        let settings = Arc::clone(settings);
        tokio::task::spawn_blocking(move || try_refresh(&settings))
    };
    update().await??;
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
                update().await??;
            }
        }
    }
    anyhow::bail!("Incus lifecycle stream closed")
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
        let deadline = Instant::now() + Duration::from_secs(5);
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
    let dir = directory(&cfg.user);
    let gid = accounts::gid(&cfg.user).map_err(anyhow::Error::msg)?;
    replace(&dir, (0, gid), read)
}

fn replace(
    dir: &Path,
    (uid, gid): (u32, u32),
    read: impl FnOnce() -> anyhow::Result<Owners>,
) -> anyhow::Result<()> {
    // Concurrent orders for different Instances must sample Incus in publication order.
    static WRITER: Mutex<()> = Mutex::new(());
    let _guard = WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    let list = OwnerList::from_claims(revision, read()?.claims);
    file.write(&path, &serde_json::to_vec(&list)?)?;
    Ok(())
}

#[derive(Deserialize)]
struct Container {
    project: String,
    name: String,
    #[serde(default)]
    state: Value,
}

#[derive(Default)]
struct Owners {
    claims: Vec<(Ipv4Addr, Option<u64>)>,
}

impl Owners {
    fn read(cfg: &Config, gateway: Ipv4Addr, subnet: Ipv4Cidr) -> anyhow::Result<Self> {
        let listed: Vec<Container> = orbit_incus::Local::default()
            .query(
                "/1.0/instances?all-projects=true&recursion=2",
                Instant::now() + Duration::from_secs(5),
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
            let Some(interfaces) = container.state["network"].as_object() else {
                continue;
            };
            let id = instances::container_instance(&container.name)
                .filter(|_| projects.contains(&container.project));
            let mut addresses: Vec<Ipv4Addr> = interfaces
                .values()
                .filter_map(|interface| interface["addresses"].as_array())
                .flatten()
                .filter(|address| address["family"] == "inet")
                .filter_map(|address| address["address"].as_str()?.parse().ok())
                .filter(|&address| address != gateway && subnet.contains(IpAddr::V4(address)))
                .collect();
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
        let publish = |entries: &[(&str, &[&str])]| {
            replace(dir.path(), test_owner(), || Ok(inventory(entries))).unwrap()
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
        assert!(replace(dir.path(), test_owner(), || anyhow::bail!("Incus down")).is_err());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        publish(&[]);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
    }
}
