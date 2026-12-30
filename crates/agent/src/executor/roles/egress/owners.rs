//! The root agent is the only writer of bridge ownership facts.

use std::{
    collections::{HashMap, HashSet},
    fs,
    net::{IpAddr, Ipv4Addr},
    os::unix::fs::{PermissionsExt as _, chown},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Context as _;
use futures::StreamExt as _;
use orbit_atomic_file::Publish;
use orbit_proxy::{
    Ipv4Cidr,
    identity::{Owner, OwnerList, SccacheDomain},
};
use serde::Deserialize;
use serde_json::Value;

use super::{Config, Settings};
use crate::executor::{
    accounts,
    instance::github,
    roles::{instance_image, instances},
};

/// Allow for cold Incus reads on hosts with many Instances.
const INCUS_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The most container states one inventory reads from Incus at once.
const STATE_WORKERS: usize = 16;

/// How long an image build waits for the subscription, a cold inventory and its container's DHCP lease.
const ADMIT_LIMIT: Duration = Duration::from_secs(120);
const ADMIT_PAUSE: Duration = Duration::from_secs(1);

pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/run").join(user)
}

/// The subscription is the sole authority for making a revision usable. The
/// writer lock orders Incus reads. The separate session lock lets cancellation
/// revoke a revision immediately, even during a blocking inventory read. No lock
/// but the writer's is held across an Incus read, and whoever needs both takes
/// the build lock before the session lock.
struct Publisher {
    writer: Mutex<()>,
    session: Mutex<Option<Session>>,
    /// The image build in progress. It lives in this process only, so no container left by an earlier agent and no
    /// published image can claim it.
    build: Mutex<Option<Build>>,
    retry: tokio::sync::Notify,
}

#[derive(Default)]
struct Session {
    token: Arc<()>,
    current: Option<(Snapshot, RevisionLock)>,
    /// The containers whose owners were revoked since the last committed read.
    pending_changes: HashSet<ContainerId>,
    /// A revocation since then that no single container accounts for.
    pending_full_refresh: bool,
}

/// An Incus project and the name of a container in it. Several containers can belong to one Instance.
type ContainerId = (String, String);

/// Whose addresses a change makes unusable until the next read.
enum Revocation {
    /// The owner that one container's addresses had.
    Container(ContainerId, Owner),
    /// The ended image build.
    Build,
    /// Every owner: the change cannot be attributed.
    All,
}

struct RevisionLock(fs::File);

impl Drop for RevisionLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the file open until exec. Revoke the
        // revision immediately, even while a child holds that descriptor.
        let _ = self.0.unlock();
    }
}

struct Subscription<'a>(&'a Publisher);

impl Subscription<'_> {
    fn changed(&self, revocation: Revocation) -> anyhow::Result<()> {
        self.0.revoke(revocation)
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
            build: Mutex::new(None),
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

    fn build(&self) -> std::sync::MutexGuard<'_, Option<Build>> {
        self.build
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drops one owner, or every owner when the change cannot be attributed, and any inventory read before now.
    fn revoke(&self, revocation: Revocation) -> anyhow::Result<()> {
        let mut guard = self.session();
        // Without a subscription nothing is usable already.
        let Some(session) = guard.as_mut() else {
            return Ok(());
        };
        // Even a start with no previous address invalidates an in-flight read.
        session.token = Arc::new(());
        let owner = match revocation {
            Revocation::Container(container, owner) => {
                session.pending_changes.insert(container);
                owner
            }
            Revocation::Build => {
                session.pending_full_refresh = true;
                Owner::Builder
            }
            Revocation::All => {
                session.pending_full_refresh = true;
                session.current = None;
                return Ok(());
            }
        };
        if let Some((snapshot, marker)) = &mut session.current {
            snapshot.list.remove(owner);
            match snapshot.commit() {
                Ok(next) => *marker = next,
                Err(error) => {
                    session.current = None;
                    self.retry.notify_one();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Whether the usable revision names the running build's container.
    fn serves_builder(&self) -> bool {
        self.session()
            .as_ref()
            .and_then(|session| session.current.as_ref())
            .is_some_and(|(snapshot, _)| snapshot.list.builder.is_some())
    }

    /// Registers `build` and waits until a usable revision names its container.
    fn admit(
        &self,
        build: Build,
        deadline: Instant,
        pause: Duration,
        refresh: impl Fn() -> anyhow::Result<()>,
    ) -> Result<BuildAccess<'_>, String> {
        let name = build.name.clone();
        {
            let mut held = self.build();
            if let Some(held) = held.as_ref() {
                return Err(format!(
                    "image.builder_unadmitted: {name}: the build in {} still holds the proxy",
                    held.name
                ));
            }
            *held = Some(build);
        }
        let access = BuildAccess(self);
        loop {
            let read = refresh();
            if self.serves_builder() {
                return Ok(access);
            }
            if Instant::now() + pause >= deadline {
                let cause = read.err().map_or_else(
                    || "no live owner list names its bridge address".to_owned(),
                    |error| error.to_string(),
                );
                return Err(format!("image.builder_unadmitted: {name}: {cause}"));
            }
            std::thread::sleep(pause);
        }
    }

    fn publish(&self, read: impl FnOnce() -> anyhow::Result<Snapshot>) -> anyhow::Result<()> {
        let _writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let token = self
            .session()
            .as_ref()
            .map(|session| Arc::clone(&session.token));
        let inventory = read();
        // Serialize only the commit with event handling. The inventory can
        // outlive a lifecycle event, a disconnect or the whole subscription.
        let mut guard = self.session();
        let result = inventory.and_then(|snapshot| {
            if let Some(session) = guard.as_mut()
                && token.is_some_and(|token| Arc::ptr_eq(&session.token, &token))
            {
                self.commit(session, snapshot)?;
            }
            Ok(())
        });
        self.settle(guard.as_mut(), result)
    }

    /// Makes `snapshot` the usable revision. It accounts for every revocation so far.
    fn commit(&self, session: &mut Session, mut snapshot: Snapshot) -> anyhow::Result<()> {
        let marker = snapshot.commit()?;
        if snapshot.owners.awaiting_address() {
            self.retry.notify_one();
        }
        session.current = Some((snapshot, marker));
        session.pending_changes.clear();
        session.pending_full_refresh = false;
        Ok(())
    }

    /// A failed read or commit leaves no owner usable until a retry succeeds.
    fn settle(
        &self,
        session: Option<&mut Session>,
        result: anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if result.is_err() {
            if let Some(session) = session {
                session.current = None;
            }
            self.retry.notify_one();
        }
        result
    }

    /// Re-reads only `container` when the usable revision accounts for every other one, and runs `full` otherwise.
    fn refresh_instance(
        &self,
        client: &orbit_incus::Local,
        cfg: &Config,
        container: &ContainerId,
        full: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let read = |bridge_gateway, subnet| {
            let deadline = Instant::now() + INCUS_READ_TIMEOUT;
            let present = Container::read(client, container, deadline)?;
            // The caller refuses this path while an image build runs, so no container is a builder.
            Ok(present
                .map(|present| ContainerEntry::new(&present, cfg, None, bridge_gateway, subnet)))
        };
        if self.publish_instance(&cfg.bridge, container, read)? {
            return Ok(());
        }
        full()
    }

    /// Publishes what `read` answers for `container`, `None` when it is stopped or gone, beside the unchanged entries
    /// of the usable revision. Answers false, without reading, when only a full inventory can be trusted.
    fn publish_instance(
        &self,
        bridge: &str,
        container: &ContainerId,
        read: impl FnOnce(Ipv4Addr, Ipv4Cidr) -> anyhow::Result<Option<ContainerEntry>>,
    ) -> anyhow::Result<bool> {
        let _writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.build().is_some() {
            return Ok(false);
        }
        let base = self
            .session()
            .as_ref()
            .and_then(|session| session.base(bridge, container));
        let Some((token, bridge_gateway, subnet)) = base else {
            return Ok(false);
        };
        let entry = read(bridge_gateway, subnet);
        let build = self.build();
        let mut guard = self.session();
        let result = entry.and_then(|entry| {
            // A lifecycle event or a build that began during the read makes it stale. Both are followed by a full
            // inventory: the subscription's after the event, and the admission's after it registered the build.
            if build.is_none()
                && let Some(session) = guard.as_mut()
                && Arc::ptr_eq(&session.token, &token)
                && let Some((snapshot, _)) = &session.current
            {
                let next = snapshot.with(container, entry);
                self.commit(session, next)?;
            }
            Ok(())
        });
        self.settle(guard.as_mut(), result).map(|()| true)
    }

    /// One delayed re-read per failed or incomplete inventory, coalescing
    /// concurrent executor requests. A complete inventory needs no timer.
    async fn retry_due(&self) {
        self.retry.notified().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

impl Session {
    /// The token, bridge address and subnet to re-read only `container` under. `None` when the usable revision is
    /// missing, is for another bridge, or lacks a change that a read of this container does not account for.
    fn base(&self, bridge: &str, container: &ContainerId) -> Option<(Arc<()>, Ipv4Addr, Ipv4Cidr)> {
        let (Snapshot { owners, .. }, _) = self.current.as_ref()?;
        let accounted = !self.pending_full_refresh
            && self.pending_changes.iter().all(|held| held == container)
            && owners.bridge == bridge;
        accounted.then(|| {
            (
                Arc::clone(&self.token),
                owners.bridge_gateway,
                owners.subnet,
            )
        })
    }
}

/// The one container an image build runs in.
#[derive(Debug, Clone)]
struct Build {
    project: String,
    name: String,
    alias: String,
}

impl Build {
    /// Whether `container` is this build's. Everything compared is set on the host, never by the guest.
    fn runs_in(&self, container: &Container) -> bool {
        container.project == self.project
            && container.name == self.name
            && instance_image::builder_names(&self.alias).contains(&container.name)
            && container.status == "Running"
            && container.config.get(instance_image::BUILDER_KEY) == Some(&self.alias)
    }
}

/// The running build's access to the internet proxy. Dropping it ends the access at once, so a build drops it while its
/// container still holds the address.
#[must_use]
pub(in crate::executor::roles) struct BuildAccess<'a>(&'a Publisher);

impl Drop for BuildAccess<'_> {
    fn drop(&mut self) {
        // Unregister first: no inventory that starts from here can name the builder, and the revocation discards
        // one that started before.
        self.0.build().take();
        if let Err(error) = self.0.revoke(Revocation::Build) {
            tracing::warn!(%error, "revoked all proxy owners with the image build's");
        }
        // The discarded inventory may have carried another container's change.
        self.0.retry.notify_one();
    }
}

/// Lets the build container `name` of image `alias` in `project` reach public destinations through the proxy until the
/// returned access is dropped. Fails when no live inventory proves which address is the container's.
pub(in crate::executor::roles) fn admit(
    cfg: &Config,
    project: &str,
    name: &str,
    alias: &str,
    deadline: Instant,
) -> Result<BuildAccess<'static>, String> {
    let build = Build {
        project: project.to_owned(),
        name: name.to_owned(),
        alias: alias.to_owned(),
    };
    let deadline = deadline.min(Instant::now() + ADMIT_LIMIT);
    PUBLISHER.admit(build, deadline, ADMIT_PAUSE, || publish_bridge(cfg))
}

struct Snapshot {
    dir: PathBuf,
    file: Publish,
    list: OwnerList,
    /// What `list` was made from. A revocation prunes only `list`, so this is current again after the next read.
    owners: Owners,
}

impl Snapshot {
    fn new(dir: PathBuf, file: Publish, revision: u64, owners: Owners) -> Self {
        Self {
            dir,
            file,
            list: OwnerList::from_claims(revision, owners.claims())
                .with_sccache_peers(owners.sccache_peers()),
            owners,
        }
    }

    /// The next snapshot, in which only the entry of `container` differs.
    fn with(&self, container: &ContainerId, entry: Option<ContainerEntry>) -> Self {
        let mut owners = self.owners.clone();
        match entry {
            Some(entry) => owners.entries.insert(container.clone(), entry),
            None => owners.entries.remove(container),
        };
        Self::new(self.dir.clone(), self.file, self.list.revision, owners)
    }

    /// Keep the previous lock until the replacement marker is locked. A
    /// reader that straddles the two renames will see a revision mismatch.
    fn commit(&mut self) -> anyhow::Result<RevisionLock> {
        self.list.revision = self
            .list
            .revision
            .checked_add(1)
            .context("owner revision exhausted")?;
        self.file.write(
            &self.dir.join("owners.json"),
            &serde_json::to_vec(&self.list)?,
        )?;
        let path = self.dir.join("owners.revision");
        self.file
            .write(&path, self.list.revision.to_string().as_bytes())?;
        let marker = fs::File::open(path)?;
        marker.try_lock()?;
        Ok(RevisionLock(marker))
    }
}

/// What a lifecycle event revokes: its container's owner, or everything when it could concern any address.
fn event_revocation(event: &Value, projects: &[String], image: &str) -> Revocation {
    event_container(event, projects, image).map_or(Revocation::All, |(container, owner)| {
        Revocation::Container(container, owner)
    })
}

fn event_container(
    event: &Value,
    projects: &[String],
    image: &str,
) -> Option<(ContainerId, Owner)> {
    let metadata = &event["metadata"];
    if metadata["action"] == "instance-renamed" {
        return None;
    }
    let source = metadata["source"]
        .as_str()?
        .strip_prefix("/1.0/instances/")?;
    let (name, query) = source.split_once('?').unwrap_or((source, ""));
    let mut project = event["project"].as_str();
    for value in query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("project="))
    {
        if project.is_some_and(|p| p != value) {
            return None;
        }
        project = Some(value);
    }
    let project = project?;
    if name.contains('/') || !projects.iter().any(|p| p == project) {
        return None;
    }
    let owner = if instance_image::reserved_alias(name, image).is_some() {
        Owner::Builder
    } else {
        Owner::Instance(instances::container_instance(name)?)
    };
    Some(((project.to_owned(), name.to_owned()), owner))
}

/// The first app role builds its image through the proxy before its role mark
/// exists. Follow the unit from installation through removal, including when
/// the node state has not otherwise changed.
pub(crate) fn track(tasks: &mut tokio::task::JoinSet<()>, settings: &Arc<Settings>) {
    let settings = Arc::clone(settings);
    track_unit(tasks, &unit_path(&settings), async move {
        if let Err(error) = subscription(&settings).await {
            tracing::warn!(%error, "lost proxy owner subscription");
        }
    });
}

fn track_unit(
    tasks: &mut tokio::task::JoinSet<()>,
    unit: &Path,
    follow: impl Future<Output = ()> + Send + 'static,
) {
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result
            && !error.is_cancelled()
        {
            tracing::warn!(%error, "proxy owner subscription task failed");
        }
    }
    if !unit.exists() {
        tasks.abort_all();
    } else if tasks.is_empty() {
        tasks.spawn(follow);
    }
}

/// Subscribe before taking the first snapshot, including after an Incus restart.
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
                    let cfg = Config::from_settings(settings);
                    match subscription.changed(event_revocation(&event, &cfg.projects, &cfg.image))
                    {
                        Ok(()) => changed.notify_one(),
                        Err(error) => tracing::warn!(%error, "prune proxy owners"),
                    }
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

/// Refresh after a change to the container `name` of `project` only. Reads that container alone when nothing else
/// changed since the last inventory, and every container otherwise.
pub(crate) fn refresh_instance(settings: &Settings, project: &str, name: &str) {
    if let Err(error) = try_refresh_instance(settings, project, name) {
        tracing::warn!(%error, container = %name, "refresh proxy owners");
    }
}

fn try_refresh_instance(settings: &Settings, project: &str, name: &str) -> anyhow::Result<()> {
    if !unit_path(settings).exists() {
        return Ok(());
    }
    let cfg = Config::from_settings(settings);
    PUBLISHER.refresh_instance(
        &orbit_incus::Local::default(),
        &cfg,
        &(project.to_owned(), name.to_owned()),
        || publish_bridge(&cfg),
    )
}

fn unit_path(settings: &Settings) -> PathBuf {
    Path::new("/etc/systemd/system").join(super::unit(settings))
}

fn try_refresh(settings: &Settings) -> anyhow::Result<()> {
    if !unit_path(settings).exists() {
        return Ok(());
    }
    publish_bridge(&Config::from_settings(settings))
}

fn publish_bridge(cfg: &Config) -> anyhow::Result<()> {
    publish(cfg, || {
        let deadline = Instant::now() + INCUS_READ_TIMEOUT;
        let address = orbit_incus::Inner::node(None)
            .and_then(|client| client.network_address(&cfg.bridge, deadline))
            .map_err(|e| anyhow::anyhow!("{}", e.detail))?
            .context("missing Instance bridge address")?;
        let (gateway, _) = address.split_once('/').context("missing bridge prefix")?;
        Owners::read(cfg, gateway.parse()?, address.parse()?)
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
        let snapshot = prepare_snapshot(&dir, (0, gid), read)?;
        crate::ai_forwarder::prepare(&dir, gid)?;
        Ok(snapshot)
    })
}

fn prepare_snapshot(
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
    let owners = read()?;
    // A previous write may have stopped between the two renames. Never
    // reuse a revision that a reader could already have sampled.
    let marked = match fs::read_to_string(marker) {
        Ok(value) => value.parse::<u64>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    let written = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<OwnerList>(&bytes)?.revision,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };
    Ok(Snapshot::new(
        dir.to_owned(),
        file,
        marked.max(written),
        owners,
    ))
}

#[derive(Deserialize)]
struct Container {
    status: String,
    project: String,
    name: String,
    /// The container's own keys, not its profiles'.
    #[serde(default)]
    config: HashMap<String, String>,
    #[serde(default)]
    expanded_devices: HashMap<String, HashMap<String, String>>,
    /// Read on its own, from the container's `/state`.
    #[serde(default)]
    state: Value,
}

impl Container {
    /// The container and its state, or `None` when Incus holds no such container or it is stopped.
    fn read(
        client: &orbit_incus::Local,
        id: &ContainerId,
        deadline: Instant,
    ) -> anyhow::Result<Option<Self>> {
        let container: Option<Self> = client
            .query_optional(&instance_path(id, ""), deadline)
            .map_err(incus_error)?;
        match container {
            Some(container) if container.status != "Stopped" => {
                container.with_state(client, deadline)
            }
            _ => Ok(None),
        }
    }

    /// This container with its state, or `None` when it was deleted since it was listed.
    fn with_state(
        mut self,
        client: &orbit_incus::Local,
        deadline: Instant,
    ) -> anyhow::Result<Option<Self>> {
        let state = client
            .query_optional(&instance_path(&self.id(), "/state"), deadline)
            .map_err(incus_error)?;
        Ok(state.map(|state| {
            self.state = state;
            self
        }))
    }

    fn id(&self) -> ContainerId {
        (self.project.clone(), self.name.clone())
    }

    /// The IPv4 addresses in `subnet`, without the bridge address, on the interfaces `include` accepts.
    fn addresses(
        &self,
        gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
        include: impl Fn(&str) -> bool,
    ) -> Vec<Ipv4Addr> {
        let mut addresses: Vec<Ipv4Addr> = self.state["network"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, _)| include(name))
            .filter_map(|(_, interface)| interface["addresses"].as_array())
            .flatten()
            .filter(|address| address["family"] == "inet")
            .filter_map(|address| address["address"].as_str()?.parse().ok())
            .filter(|&address| address != gateway && subnet.contains(IpAddr::V4(address)))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        addresses
    }

    /// Whether the guest interface `name` is a NIC the host attached to `bridge`.
    fn on_bridge(&self, name: &str, bridge: &str) -> bool {
        self.expanded_devices.iter().any(|(device, keys)| {
            let key = |key: &str| keys.get(key).map(String::as_str);
            key("type") == Some("nic")
                && key("network") == Some(bridge)
                && key("name").unwrap_or(device) == name
        })
    }
}

fn instance_path((project, name): &ContainerId, part: &str) -> String {
    format!(
        "/1.0/instances/{}{part}?project={}",
        orbit_incus::encoded(name),
        orbit_incus::encoded(project)
    )
}

fn incus_error(error: orbit_incus::Failure) -> anyhow::Error {
    anyhow::anyhow!("{}", error.detail)
}

/// Adds the state of every listed container, over at most [`STATE_WORKERS`] requests at once. Leaves out a container
/// deleted since the listing. The first failure stops the other workers and fails the read.
fn read_states(
    client: &orbit_incus::Local,
    listed: Vec<Container>,
    deadline: Instant,
) -> anyhow::Result<Vec<Container>> {
    let workers = listed.len().min(STATE_WORKERS);
    let queue = Mutex::new(listed.into_iter());
    let failed = AtomicBool::new(false);
    let work = || {
        let mut present = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let next = queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .next();
            let Some(container) = next else { break };
            present.extend(
                container
                    .with_state(client, deadline)
                    .inspect_err(|_| failed.store(true, Ordering::Relaxed))?,
            );
        }
        Ok(present)
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
        let mut present = Vec::new();
        for worker in workers {
            let read: anyhow::Result<Vec<Container>> = worker
                .join()
                .map_err(|_| anyhow::anyhow!("a container state reader panicked"))?;
            present.extend(read?);
        }
        Ok(present)
    })
}

/// What one container that is not stopped claims on the bridge.
#[derive(Clone)]
struct ContainerEntry {
    claims: Vec<(Ipv4Addr, Option<Owner>)>,
    /// It runs for an owner and has no address yet.
    awaiting_address: bool,
    /// Whose compiled code it shares: a development container's, by its restriction. No other container shares any.
    sccache: Option<SccacheDomain>,
}

impl ContainerEntry {
    fn new(
        container: &Container,
        cfg: &Config,
        build: Option<&Build>,
        bridge_gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> Self {
        let ours = cfg.projects.contains(&container.project);
        let mut owner = if ours && build.is_some_and(|build| build.runs_in(container)) {
            Some(Owner::Builder)
        } else {
            instances::container_instance(&container.name)
                .filter(|_| ours)
                .map(Owner::Instance)
        };
        let addresses = container.addresses(bridge_gateway, subnet, |_| true);
        let awaiting_address =
            owner.is_some() && container.status == "Running" && addresses.is_empty();
        // A guest can put any address on an interface of its own. A build is admitted only at the one address
        // it has, on the NIC the host filters.
        if owner == Some(Owner::Builder)
            && (addresses.len() != 1
                || addresses
                    != container.addresses(bridge_gateway, subnet, |name| {
                        container.on_bridge(name, &cfg.bridge)
                    }))
        {
            owner = None;
        }
        let sccache = (matches!(owner, Some(Owner::Instance(_)))
            && cfg.dev_projects.contains(&container.project))
        .then(|| {
            if github::restricted_config(|key| container.config.get(key).map(String::as_str)) {
                SccacheDomain::Restricted
            } else {
                SccacheDomain::Unrestricted
            }
        });
        Self {
            sccache,
            claims: addresses
                .into_iter()
                .map(|address| (address, owner))
                .collect(),
            awaiting_address,
        }
    }
}

/// Every container that is not stopped, in every project, and the bridge its claims are for.
#[derive(Clone)]
struct Owners {
    bridge: String,
    bridge_gateway: Ipv4Addr,
    subnet: Ipv4Cidr,
    entries: HashMap<ContainerId, ContainerEntry>,
}

impl Owners {
    fn read(cfg: &Config, gateway: Ipv4Addr, subnet: Ipv4Cidr) -> anyhow::Result<Self> {
        // Read inside the publication, after it sampled the session: an ended build discards this inventory.
        let build = PUBLISHER.build().clone();
        Self::read_from(
            &orbit_incus::Local::default(),
            cfg,
            build.as_ref(),
            gateway,
            subnet,
        )
    }

    fn read_from(
        client: &orbit_incus::Local,
        cfg: &Config,
        build: Option<&Build>,
        gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> anyhow::Result<Self> {
        let deadline = Instant::now() + INCUS_READ_TIMEOUT;
        // Incus reads the state of every container before it filters a `recursion=2` listing, stopped ones included.
        // Keep frozen owners because the subscription does not refresh on thaw.
        let listed = client
            .query(
                "/1.0/instances?all-projects=true&recursion=1&filter=status%20ne%20Stopped",
                deadline,
            )
            .map_err(incus_error)?;
        let present = read_states(client, listed, deadline)?;
        Ok(Self::inventory(&present, cfg, build, gateway, subnet))
    }

    fn inventory(
        present: &[Container],
        cfg: &Config,
        build: Option<&Build>,
        bridge_gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> Self {
        let entry = |container| ContainerEntry::new(container, cfg, build, bridge_gateway, subnet);
        Self {
            bridge: cfg.bridge.clone(),
            bridge_gateway,
            subnet,
            entries: present
                .iter()
                .map(|container| (container.id(), entry(container)))
                .collect(),
        }
    }

    fn claims(&self) -> impl Iterator<Item = (Ipv4Addr, Option<Owner>)> + '_ {
        self.entries
            .values()
            .flat_map(|entry| entry.claims.iter().copied())
    }

    /// The addresses of the containers that may use the compiler cache, whoever else claims them.
    fn sccache_peers(&self) -> impl Iterator<Item = (Ipv4Addr, SccacheDomain)> + '_ {
        self.entries.values().flat_map(|entry| {
            let domain = entry.sccache;
            entry
                .claims
                .iter()
                .filter_map(move |&(address, _)| Some((address, domain?)))
        })
    }

    fn awaiting_address(&self) -> bool {
        self.entries.values().any(|entry| entry.awaiting_address)
    }
}

#[cfg(test)]
pub(in crate::executor::roles) mod tests {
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

    const ALIAS: &str = "orbit-instance-0123456789ab";
    const BUILDER: &str = "orbit-instance-0123456789ab-build";

    fn cfg() -> Config {
        Config::from_settings(&crate::executor::roles::tests::settings("orbit"))
    }

    fn build() -> Build {
        Build {
            project: "orbit-instances".into(),
            name: BUILDER.into(),
            alias: ALIAS.into(),
        }
    }

    /// A running container on the guarded bridge, as Incus lists it.
    pub(in crate::executor::roles) fn guest(name: &str, addresses: &[&str]) -> Value {
        let addresses: Vec<_> = addresses
            .iter()
            .map(|ip| json!({"family": "inet", "address": ip}))
            .collect();
        json!({
            "status": "Running", "project": "orbit-instances", "name": name, "config": {},
            "expanded_devices": {"eth0": {"type": "nic", "name": "eth0", "network": cfg().bridge}},
            "state": {"network": {"eth0": {"addresses": addresses}}},
        })
    }

    /// The build container of image `alias`.
    pub(in crate::executor::roles) fn builder(
        name: &str,
        alias: &str,
        addresses: &[&str],
    ) -> Value {
        let mut listed = guest(name, addresses);
        listed["config"][instance_image::BUILDER_KEY] = json!(alias);
        listed
    }

    fn read(listed: &[Value], build: Option<&Build>) -> Owners {
        let listed: Vec<Container> = serde_json::from_value(json!(listed)).unwrap();
        Owners::inventory(
            &listed,
            &cfg(),
            build,
            "10.1.0.1".parse().unwrap(),
            "10.1.0.0/24".parse().unwrap(),
        )
    }

    fn inventory(entries: &[(&str, &[&str])]) -> Owners {
        let listed: Vec<_> = entries
            .iter()
            .map(|(name, addresses)| guest(name, addresses))
            .collect();
        read(&listed, None)
    }

    /// A node's owner publication in a scratch folder, for the tests of an image build.
    pub(in crate::executor::roles) struct TestProxy {
        dir: tempfile::TempDir,
        publisher: Publisher,
    }

    impl TestProxy {
        pub(in crate::executor::roles) fn connected() -> Self {
            let proxy = Self {
                dir: tempfile::tempdir().unwrap(),
                publisher: Publisher::new(),
            };
            proxy.connect();
            proxy
        }

        pub(in crate::executor::roles) fn connect(&self) {
            std::mem::forget(self.publisher.subscribe());
        }

        pub(in crate::executor::roles) fn disconnect(&self) {
            drop(Subscription(&self.publisher));
        }

        /// Publishes one inventory of `listed`, as a refresh does.
        pub(in crate::executor::roles) fn refresh(&self, listed: &[Value]) -> anyhow::Result<()> {
            self.publisher.publish(|| {
                let build = self.publisher.build().clone();
                prepare_snapshot(self.dir.path(), test_owner(), || {
                    Ok(read(listed, build.as_ref()))
                })
            })
        }

        pub(in crate::executor::roles) fn admit(
            &self,
            name: &str,
            alias: &str,
            deadline: Instant,
            listed: impl Fn() -> Vec<Value>,
        ) -> Result<BuildAccess<'_>, String> {
            let build = Build {
                name: name.into(),
                alias: alias.into(),
                ..build()
            };
            self.publisher
                .admit(build, deadline, Duration::from_millis(1), || {
                    self.refresh(&listed())
                })
        }

        /// What the proxy process makes of a request from `address`.
        pub(in crate::executor::roles) fn identity(&self, address: &str) -> Identity {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .unwrap()
                .block_on(resolve(self.dir.path(), address.parse().unwrap()))
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    fn publish_entries(publisher: &Publisher, dir: &Path, entries: &[(&str, &[&str])]) {
        publisher
            .publish(|| prepare_snapshot(dir, test_owner(), || Ok(inventory(entries))))
            .unwrap();
    }

    fn lifecycle(action: &str, project: &str, name: &str) -> Revocation {
        let event = json!({
            "project": project,
            "metadata": {
                "action": action,
                "source": format!("/1.0/instances/{name}?project={project}"),
            }
        });
        event_revocation(&event, &["orbit-instances".into()], "orbit-instance")
    }

    const BOTH: &[(&str, &[&str])] = &[
        ("instance-7", &["10.1.0.4"]),
        ("instance-8", &["10.1.0.5", "10.1.0.6"]),
    ];

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_serves_image_builder_before_first_role_mark() {
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("orbit-proxy.service");
        let mut tasks = tokio::task::JoinSet::new();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Arc::new(Publisher::new());
        let follow = || {
            let publisher = publisher.clone();
            let path = dir.path().to_owned();
            async move {
                let _session = publisher.subscribe();
                publish_entries(&publisher, &path, &[(BUILDER, &["10.1.0.4"])]);
                std::future::pending::<()>().await;
            }
        };

        track_unit(&mut tasks, &unit, follow());
        assert!(tasks.is_empty());
        fs::write(&unit, b"").unwrap();
        track_unit(&mut tasks, &unit, follow());
        track_unit(&mut tasks, &unit, follow());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
        assert_eq!(tasks.len(), 1);

        // The build waits for its container's lease, so its first fetch already has an owner.
        let reads = std::cell::Cell::new(0);
        let access = publisher
            .admit(build(), soon(), Duration::ZERO, || {
                reads.set(reads.get() + 1);
                let addresses: &[&str] = if reads.get() == 1 { &[] } else { &["10.1.0.4"] };
                publisher.publish(|| {
                    let build = publisher.build().clone();
                    prepare_snapshot(dir.path(), test_owner(), || {
                        let owners = read(&[builder(BUILDER, ALIAS, addresses)], build.as_ref());
                        assert_eq!(owners.awaiting_address(), addresses.is_empty());
                        Ok(owners)
                    })
                })?;
                assert_eq!(publisher.serves_builder(), reads.get() == 2);
                Ok(())
            })
            .unwrap();
        assert_eq!(reads.get(), 2);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Builder);
        drop(access);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);

        fs::remove_file(&unit).unwrap();
        track_unit(&mut tasks, &unit, follow());
        let stopped = tokio::time::timeout(Duration::from_secs(1), tasks.join_next())
            .await
            .expect("removing the proxy unit must stop its owner subscription");
        assert!(stopped.unwrap().unwrap_err().is_cancelled());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_wake_of_one_instance_keeps_others_resolving() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Publisher::new();
        let session = publisher.subscribe();
        let peer = "10.1.0.4".parse().unwrap();
        publish_entries(&publisher, dir.path(), &BOTH[..1]);
        for action in ["instance-started", "instance-stopped"] {
            let start = tokio::time::Instant::now();
            session
                .changed(lifecycle(action, "orbit-instances", "instance-8"))
                .unwrap();
            assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
            for ip in ["10.1.0.5", "10.1.0.6"] {
                assert_eq!(
                    resolve(dir.path(), ip.parse().unwrap()).await,
                    Identity::Unknown
                );
            }
            assert_eq!(start.elapsed(), Duration::ZERO);
            if action == "instance-started" {
                publish_entries(&publisher, dir.path(), BOTH);
                assert_eq!(
                    resolve(dir.path(), "10.1.0.5".parse().unwrap()).await,
                    Identity::Instance(8)
                );
            }
        }
    }

    #[tokio::test]
    async fn proxy_identity_slow_inventory_keeps_valid_instances() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Arc::new(Publisher::new());
        let _session = publisher.subscribe();
        publish_entries(&publisher, dir.path(), BOTH);
        let marker = dir.path().join("owners.revision");
        let before = fs::read(&marker).unwrap();
        let (started, reading) = tokio::sync::oneshot::channel();
        let (resume, blocked) = std::sync::mpsc::channel();
        let writer = Arc::clone(&publisher);
        let path = dir.path().to_owned();
        let refresh = tokio::task::spawn_blocking(move || {
            writer.publish(|| {
                prepare_snapshot(&path, test_owner(), || {
                    started.send(()).unwrap();
                    blocked.recv()?;
                    Ok(inventory(BOTH))
                })
            })
        });
        reading.await.unwrap();
        assert_eq!(fs::read(&marker).unwrap(), before);
        assert_eq!(
            resolve(dir.path(), "10.1.0.4".parse().unwrap()).await,
            Identity::Instance(7)
        );
        resume.send(()).unwrap();
        refresh.await.unwrap().unwrap();
        assert_ne!(fs::read(marker).unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_stale_inventory_after_event_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Publisher::new();
        let session = publisher.subscribe();
        publish_entries(&publisher, dir.path(), BOTH);
        let path = dir.path().join("owners.json");
        let mut pruned = Vec::new();
        publisher
            .publish(|| {
                prepare_snapshot(dir.path(), test_owner(), || {
                    let sampled = inventory(BOTH);
                    session.changed(lifecycle(
                        "instance-deleted",
                        "orbit-instances",
                        "instance-8",
                    ))?;
                    pruned = fs::read(&path)?;
                    Ok(sampled)
                })
            })
            .unwrap();
        assert_eq!(fs::read(path).unwrap(), pruned);
        assert_eq!(
            resolve(dir.path(), "10.1.0.5".parse().unwrap()).await,
            Identity::Unknown
        );
        assert_eq!(
            resolve(dir.path(), "10.1.0.4".parse().unwrap()).await,
            Identity::Instance(7)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_restart_restores_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Publisher::new();
        let peer = "10.1.0.4".parse().unwrap();
        let session = publisher.subscribe();
        publish_entries(&publisher, dir.path(), BOTH);
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        // Model a concurrent fork holding the old marker open until exec.
        let _inherited = {
            let guard = publisher.session();
            let (_, RevisionLock(marker)) = guard.as_ref().unwrap().current.as_ref().unwrap();
            marker.try_clone().unwrap()
        };
        drop(session);

        let start = tokio::time::Instant::now();
        let (identity, _session) = tokio::join!(resolve(dir.path(), peer), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let session = publisher.subscribe();
            tokio::time::sleep(Duration::from_secs(1)).await;
            publish_entries(&publisher, dir.path(), &[("instance-8", &["10.1.0.4"])]);
            session
        });
        assert_eq!(identity, Identity::Instance(8));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_unattributed_event_revokes_all() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Publisher::new();
        let session = publisher.subscribe();
        let peer = "10.1.0.4".parse().unwrap();
        for event in [
            lifecycle("instance-renamed", "orbit-instances", "instance-8"),
            lifecycle("instance-stopped", "foreign", "instance-8"),
            lifecycle("instance-restored", "orbit-instances", "other"),
        ] {
            publish_entries(&publisher, dir.path(), BOTH);
            session.changed(event).unwrap();
            assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        }
        publish_entries(&publisher, dir.path(), BOTH);
        assert!(publisher.publish(|| anyhow::bail!("Incus down")).is_err());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
    }

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_failed_prune_revokes_and_skips_interrupted_revision() {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Publisher::new();
        let session = publisher.subscribe();
        publish_entries(&publisher, dir.path(), BOTH);
        let marker = dir.path().join("owners.revision");
        let previous = dir.path().join("previous");
        fs::rename(&marker, &previous).unwrap();
        fs::create_dir(&marker).unwrap();
        assert!(
            session
                .changed(lifecycle(
                    "instance-stopped",
                    "orbit-instances",
                    "instance-8"
                ))
                .is_err()
        );
        fs::remove_dir(&marker).unwrap();
        fs::rename(previous, &marker).unwrap();
        fs::File::open(&marker).unwrap().try_lock_shared().unwrap();
        let interrupted: OwnerList =
            serde_json::from_slice(&fs::read(dir.path().join("owners.json")).unwrap()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), publisher.retry_due())
            .await
            .unwrap();
        publish_entries(&publisher, dir.path(), BOTH);
        let revision: u64 = fs::read_to_string(marker).unwrap().parse().unwrap();
        assert!(revision > interrupted.revision);
        assert_eq!(
            resolve(dir.path(), "10.1.0.5".parse().unwrap()).await,
            Identity::Instance(8)
        );
    }

    const LISTING: &str =
        "/1.0/instances?all-projects=true&recursion=1&filter=status%20ne%20Stopped";

    /// A fake Incus and the proxy's view of what the agent publishes from it.
    struct Host {
        fake: orbit_incus::fake::Fake,
        proxy: TestProxy,
    }

    impl Host {
        /// Holds `containers`, and has published one full inventory of them.
        fn published(containers: &[Value]) -> Self {
            let host = Self {
                fake: orbit_incus::fake::Fake::new(),
                proxy: TestProxy::connected(),
            };
            host.hold(containers);
            host.full().unwrap();
            host
        }

        /// Makes `containers` the full listing, each with its own document and state.
        fn hold(&self, containers: &[Value]) {
            let mut listed = Vec::new();
            for container in containers {
                let metadata = self.put(container);
                if metadata["status"] != "Stopped" {
                    listed.push(metadata);
                }
            }
            self.fake.insert(LISTING, json!(listed));
        }

        /// Changes one container without the listing. Answers its metadata, which holds no state.
        fn put(&self, container: &Value) -> Value {
            let mut metadata = container.clone();
            let state = metadata.as_object_mut().unwrap().remove("state").unwrap();
            let id = (
                container["project"].as_str().unwrap().to_owned(),
                container["name"].as_str().unwrap().to_owned(),
            );
            self.fake.insert(&instance_path(&id, "/state"), state);
            self.fake.insert(&instance_path(&id, ""), metadata.clone());
            metadata
        }

        fn client(&self) -> orbit_incus::Local {
            orbit_incus::Local::at(&self.fake.socket())
        }

        fn read(&self) -> anyhow::Result<Owners> {
            let build = self.proxy.publisher.build().clone();
            Owners::read_from(
                &self.client(),
                &cfg(),
                build.as_ref(),
                "10.1.0.1".parse().unwrap(),
                "10.1.0.0/24".parse().unwrap(),
            )
        }

        fn full(&self) -> anyhow::Result<()> {
            self.proxy
                .publisher
                .publish(|| prepare_snapshot(self.proxy.dir.path(), test_owner(), || self.read()))
        }

        /// Refreshes `name` and answers the paths it asked Incus for.
        fn refresh(&self, name: &str) -> anyhow::Result<Vec<String>> {
            let before = self.fake.calls().len();
            self.proxy.publisher.refresh_instance(
                &self.client(),
                &cfg(),
                &("orbit-instances".into(), name.into()),
                || self.full(),
            )?;
            let calls = self.fake.calls().split_off(before);
            assert!(calls.iter().all(|call| call.method == "GET"));
            Ok(calls.into_iter().map(|call| call.target).collect())
        }

        fn event(&self, action: &str, name: &str) {
            self.proxy
                .publisher
                .revoke(lifecycle(action, "orbit-instances", name))
                .unwrap();
        }

        /// Whether a refresh was left to follow by itself.
        fn retries(&self) -> bool {
            use futures::FutureExt as _;
            self.proxy
                .publisher
                .retry
                .notified()
                .now_or_never()
                .is_some()
        }

        #[track_caller]
        fn resolves(&self, expected: &[(&str, Identity)]) {
            for (address, identity) in expected {
                assert_eq!(self.proxy.identity(address), *identity, "{address}");
            }
        }
    }

    fn with_status(mut container: Value, status: &str) -> Value {
        container["status"] = json!(status);
        container
    }

    fn in_project(mut container: Value, project: &str) -> Value {
        container["project"] = json!(project);
        container
    }

    /// The two reads of a refresh that asks for one container only.
    fn single(name: &str) -> Vec<String> {
        ["", "/state"]
            .map(|part| instance_path(&("orbit-instances".into(), name.into()), part))
            .into()
    }

    #[test]
    fn proxy_identity_queries_non_stopped_instances_and_keeps_frozen_owners() {
        let host = Host {
            fake: orbit_incus::fake::Fake::new(),
            proxy: TestProxy::connected(),
        };
        let mut containers = vec![
            guest("instance-7", &["10.1.0.4"]),
            with_status(guest("instance-8", &["10.1.0.5"]), "Frozen"),
            guest("instance-9", &["10.1.0.6"]),
            in_project(guest("web", &["10.1.0.6"]), "a b&c"),
            with_status(guest("instance-10", &["10.1.0.7"]), "Stopped"),
        ];
        // More containers than there are workers.
        for id in 100..140 {
            containers.push(guest(&format!("instance-{id}"), &[&format!("10.1.0.{id}")]));
        }
        host.hold(&containers);

        let owners = host.read().unwrap();
        assert!(!owners.awaiting_address());
        let mut expected: HashMap<Ipv4Addr, u64> = (100..140)
            .map(|id: u8| (Ipv4Addr::new(10, 1, 0, id), id.into()))
            .collect();
        expected.insert("10.1.0.4".parse().unwrap(), 7);
        expected.insert("10.1.0.5".parse().unwrap(), 8);
        let list = OwnerList::from_claims(1, owners.claims());
        assert_eq!(list.owners, expected, "a foreign claim makes .6 nobody's");

        let calls = host.fake.calls();
        assert!(calls.iter().all(|call| call.method == "GET"));
        let targets: Vec<_> = calls.iter().map(|call| call.target.as_str()).collect();
        assert_eq!(targets[0], LISTING);
        assert_eq!(targets.len(), 1 + 44, "one state for each listed container");
        assert!(targets.contains(&"/1.0/instances/web/state?project=a%20b%26c"));
        assert!(!targets.iter().any(|target| target.contains("instance-10/")));

        host.hold(&[guest("instance-9", &[])]);
        assert!(host.read().unwrap().awaiting_address());
        host.hold(&[]);
        assert!(host.read().unwrap().entries.is_empty());
    }

    #[test]
    fn proxy_identity_inventory_skips_deleted_containers_and_fails_closed() {
        use orbit_incus::fake::Fault;
        let host = Host::published(&[
            guest("instance-7", &["10.1.0.4"]),
            guest("instance-8", &["10.1.0.5"]),
        ]);
        let state = "/1.0/instances/instance-8/state";
        host.fake.fail_next("GET", state, Fault::Refused(404));
        host.full().unwrap();
        host.resolves(&[
            ("10.1.0.4", Identity::Instance(7)),
            ("10.1.0.5", Identity::Unknown),
        ]);
        assert!(!host.retries());
        host.fake.fail_next("GET", state, Fault::Refused(500));
        assert!(host.full().is_err());
        assert!(host.retries());
        host.resolves(&[("10.1.0.4", Identity::Unavailable)]);
    }

    #[test]
    fn refresh_instance_reads_only_its_container() {
        let host = Host::published(&[
            guest("instance-7", &["10.1.0.4"]),
            guest("instance-8", &["10.1.0.5"]),
            in_project(guest("web", &["10.1.0.9"]), "foreign"),
        ]);
        let peer = ("10.1.0.4", Identity::Instance(7));
        let refresh = |container: Value| {
            host.put(&container);
            assert_eq!(host.refresh("instance-8").unwrap(), single("instance-8"));
        };

        refresh(guest("instance-8", &["10.1.0.6"]));
        host.resolves(&[
            peer,
            ("10.1.0.5", Identity::Unknown),
            ("10.1.0.6", Identity::Instance(8)),
        ]);
        refresh(with_status(guest("instance-8", &["10.1.0.6"]), "Frozen"));
        host.resolves(&[peer, ("10.1.0.6", Identity::Instance(8))]);

        // An address that an unchanged container holds is nobody's, and the holder's again once it is released.
        refresh(guest("instance-8", &["10.1.0.4"]));
        host.resolves(&[("10.1.0.4", Identity::Unknown)]);
        refresh(guest("instance-8", &["10.1.0.9"]));
        host.resolves(&[peer, ("10.1.0.9", Identity::Unknown)]);

        assert!(!host.retries());
        refresh(guest("instance-8", &[]));
        assert!(host.retries(), "its lease is still to come");
        // Another container's refresh keeps waiting for it.
        assert_eq!(host.refresh("instance-7").unwrap(), single("instance-7"));
        assert!(host.retries());

        refresh(guest("instance-8", &["10.1.0.6"]));
        assert!(!host.retries());
        host.put(&with_status(guest("instance-8", &["10.1.0.6"]), "Stopped"));
        assert_eq!(
            host.refresh("instance-8").unwrap(),
            single("instance-8")[..1]
        );
        host.resolves(&[peer, ("10.1.0.6", Identity::Unknown)]);
    }

    #[test]
    fn refresh_instance_drops_a_deleted_container_and_fails_closed() {
        use orbit_incus::fake::Fault;
        for part in ["", "/state"] {
            let host = Host::published(&[
                guest("instance-7", &["10.1.0.4"]),
                guest("instance-8", &["10.1.0.5"]),
            ]);
            let path = format!("/1.0/instances/instance-8{part}");
            host.fake.fail_next("GET", &path, Fault::Refused(404));
            assert!(
                !host
                    .refresh("instance-8")
                    .unwrap()
                    .contains(&LISTING.into())
            );
            host.resolves(&[
                ("10.1.0.4", Identity::Instance(7)),
                ("10.1.0.5", Identity::Unknown),
            ]);
            host.fake.fail_next("GET", &path, Fault::Refused(500));
            assert!(host.refresh("instance-8").is_err());
            assert!(host.retries());
            host.resolves(&[("10.1.0.4", Identity::Unavailable)]);
            // Without a usable revision the next refresh reads everything.
            assert_eq!(host.refresh("instance-8").unwrap()[0], LISTING);
            host.resolves(&[
                ("10.1.0.4", Identity::Instance(7)),
                ("10.1.0.5", Identity::Instance(8)),
            ]);
        }
    }

    #[test]
    fn refresh_instance_accounts_only_for_its_own_revocation() {
        const RELEASE: &str = "instance-8-0123456789ab";
        let host = Host::published(&[
            guest("instance-7", &["10.1.0.4"]),
            guest("instance-8", &["10.1.0.5"]),
            guest(RELEASE, &["10.1.0.6"]),
        ]);
        let all = [
            ("10.1.0.4", Identity::Instance(7)),
            ("10.1.0.5", Identity::Instance(8)),
        ];
        // Its own events, however many, need no other read, and the read clears them.
        host.event("instance-stopped", "instance-7");
        host.event("instance-started", "instance-7");
        host.resolves(&[("10.1.0.4", Identity::Unknown)]);
        for name in ["instance-7", "instance-8"] {
            assert_eq!(host.refresh(name).unwrap(), single(name));
            host.resolves(&all);
        }

        // Another container's needs the full inventory, even when that container is of the same Instance.
        for (changed, refreshed) in [("instance-7", "instance-8"), (RELEASE, "instance-8")] {
            host.event("instance-stopped", changed);
            host.event("instance-started", refreshed);
            assert_eq!(host.refresh(refreshed).unwrap()[0], LISTING, "{changed}");
            host.resolves(&all);
            assert_eq!(host.refresh(refreshed).unwrap(), single(refreshed));
        }

        // So does an event that names no container of ours, and a new subscription.
        host.proxy
            .publisher
            .revoke(lifecycle("instance-started", "foreign", "web"))
            .unwrap();
        assert_eq!(host.refresh("instance-8").unwrap()[0], LISTING);
        host.proxy.disconnect();
        host.proxy.connect();
        assert_eq!(host.refresh("instance-8").unwrap()[0], LISTING);
        host.resolves(&all);

        // And a revision for another bridge.
        let mut moved = cfg();
        moved.bridge = "other0".into();
        let full = std::cell::Cell::new(false);
        host.proxy
            .publisher
            .refresh_instance(
                &host.client(),
                &moved,
                &("orbit-instances".into(), "instance-8".into()),
                || {
                    full.set(true);
                    Ok(())
                },
            )
            .unwrap();
        assert!(full.get());
    }

    #[test]
    fn refresh_instance_reads_everything_around_an_image_build() {
        let host = Host::published(&[
            guest("instance-7", &["10.1.0.4"]),
            builder(BUILDER, ALIAS, &["10.1.0.5"]),
        ]);
        let access = host
            .proxy
            .publisher
            .admit(build(), soon(), Duration::ZERO, || host.full())
            .unwrap();
        assert_eq!(host.refresh("instance-7").unwrap()[0], LISTING);
        host.resolves(&[("10.1.0.5", Identity::Builder)]);
        drop(access);
        host.resolves(&[("10.1.0.5", Identity::Unknown)]);
        assert_eq!(host.refresh("instance-7").unwrap()[0], LISTING);
        assert_eq!(host.refresh("instance-7").unwrap(), single("instance-7"));
        host.resolves(&[
            ("10.1.0.4", Identity::Instance(7)),
            ("10.1.0.5", Identity::Unknown),
        ]);
    }

    #[test]
    fn refresh_instance_discards_a_read_that_a_change_overtook() {
        let host = Host::published(&[
            guest("instance-7", &["10.1.0.4"]),
            guest("instance-8", &["10.1.0.5"]),
        ]);
        let publisher = &host.proxy.publisher;
        let target: ContainerId = ("orbit-instances".into(), "instance-8".into());
        let overtaken = |change: &dyn Fn()| {
            let read = |bridge_gateway, subnet| {
                let deadline = Instant::now() + INCUS_READ_TIMEOUT;
                let sampled = Container::read(&host.client(), &target, deadline)?.unwrap();
                change();
                let entry = ContainerEntry::new(&sampled, &cfg(), None, bridge_gateway, subnet);
                Ok(Some(entry))
            };
            let published = publisher.publish_instance(&cfg().bridge, &target, read);
            assert!(published.unwrap());
        };

        // The revoked owners stay revoked: the refreshed container's, and an unchanged one's.
        for (name, address) in [("instance-8", "10.1.0.5"), ("instance-7", "10.1.0.4")] {
            overtaken(&|| host.event("instance-stopped", name));
            host.resolves(&[(address, Identity::Unknown)]);
            host.full().unwrap();
        }
        overtaken(&|| {
            host.proxy.disconnect();
            host.proxy.connect();
        });
        host.resolves(&[("10.1.0.5", Identity::Unavailable)]);
        host.full().unwrap();

        // A build that registered meanwhile is left to its own admission.
        let marker = host.proxy.dir.path().join("owners.revision");
        let before = fs::read(&marker).unwrap();
        overtaken(&|| *publisher.build() = Some(build()));
        assert_eq!(fs::read(&marker).unwrap(), before);
    }

    #[test]
    fn proxy_identity_owner_list_written_atomically_with_mode_0640() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owners.json");
        let publisher = Publisher::new();
        let _session = publisher.subscribe();
        publish_entries(&publisher, dir.path(), &[]);
        let first = fs::File::open(&path).unwrap();
        publish_entries(&publisher, dir.path(), &BOTH[..1]);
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
        let publish =
            |entries: &[(&str, &[&str])]| publish_entries(&publisher, dir.path(), entries);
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

    #[tokio::test(start_paused = true)]
    async fn proxy_identity_reconnect_requires_a_fresh_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let peer = "10.1.0.4".parse().unwrap();
        let publisher = Publisher::new();
        let publish = |name| publish_entries(&publisher, dir.path(), &[(name, &["10.1.0.4"])]);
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
                prepare_snapshot(dir.path(), test_owner(), || {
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
            publisher.publish(|| prepare_snapshot(dir.path(), test_owner(), || Ok(owners)))
        });
        tokio::pin!(updates);
        assert!(futures::poll!(&mut updates).is_pending());
        session
            .changed(lifecycle(
                "instance-started",
                "orbit-instances",
                "instance-7",
            ))
            .unwrap();
        changed.notify_one();
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unknown);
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
                prepare_snapshot(dir.path(), test_owner(), || {
                    Ok(inventory(&[("instance-7", &["10.1.0.4"])]))
                })
            })
        });
        tokio::pin!(updates);
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
        assert!(
            publisher
                .publish(
                    || prepare_snapshot(dir.path(), test_owner(), || anyhow::bail!("Incus down"))
                )
                .is_err()
        );
        assert_eq!(resolve(dir.path(), peer).await, Identity::Unavailable);
        assert!(futures::poll!(&mut updates).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures::poll!(&mut updates).is_pending());
        assert_eq!(resolve(dir.path(), peer).await, Identity::Instance(7));
    }

    /// Everything the compiler cache trusts is set on the host. A development container's sole address is a peer in the
    /// domain of its restriction, and nothing else is one.
    #[test]
    fn development_containers_are_sccache_peers_in_the_domain_of_their_restriction() {
        use SccacheDomain::{Restricted, Unrestricted};
        let mut settings = crate::executor::roles::tests::settings("orbit");
        settings.role_settings = Some(orbit_proto::RoleSettings {
            nested_fleet: Some(true),
            ..orbit_proto::RoleSettings::default()
        });
        let cfg = Config::from_settings(&settings);
        let marked = |name: &str, address: &str, key: &str| {
            let mut listed = guest(name, &[address]);
            listed["config"][key] = json!("true");
            listed
        };
        let listed = [
            guest("instance-1", &["10.1.0.11"]),
            in_project(guest("instance-2", &["10.1.0.12"]), "orbit-nested"),
            in_project(guest("instance-3-abc", &["10.1.0.13"]), "orbit-releases"),
            in_project(
                guest("prepare-instance-3", &["10.1.0.14"]),
                "orbit-releases",
            ),
            marked("instance-4", "10.1.0.15", "user.orbit.restricted"),
            // A clone from before the mark has only the older one.
            marked("instance-5", "10.1.0.16", "user.orbit.restricted_guest"),
            builder(BUILDER, ALIAS, &["10.1.0.17"]),
            guest("web", &["10.1.0.18"]),
            in_project(guest("instance-6", &["10.1.0.19"]), "foreign"),
            // An address two containers claim is nobody's.
            guest("instance-7", &["10.1.0.20", "10.1.0.21"]),
            marked("instance-8", "10.1.0.21", "user.orbit.restricted"),
            // A task's nested fleet.
            in_project(
                marked("instance-9", "10.1.0.22", "user.orbit.restricted"),
                "orbit-nested",
            ),
            // A mark grants a production container nothing.
            in_project(
                marked("instance-10-abc", "10.1.0.23", "user.orbit.restricted"),
                "orbit-releases",
            ),
        ];
        let listed: Vec<Container> = serde_json::from_value(json!(listed)).unwrap();
        let owners = Owners::inventory(
            &listed,
            &cfg,
            Some(&build()),
            "10.1.0.1".parse().unwrap(),
            "10.1.0.0/24".parse().unwrap(),
        );
        let snapshot = Snapshot::new(PathBuf::new(), Publish::new(0o640), 1, owners);
        assert!(snapshot.list.builder.is_some());
        assert_eq!(
            snapshot.list.sccache_peers,
            [
                ("10.1.0.11", Unrestricted),
                ("10.1.0.12", Unrestricted),
                ("10.1.0.15", Restricted),
                ("10.1.0.16", Restricted),
                ("10.1.0.20", Unrestricted),
                ("10.1.0.22", Restricted),
            ]
            .map(|(address, domain)| (address.parse().unwrap(), domain))
            .into()
        );
        // The next read of one container that became restricted moves it.
        let restricted: Container =
            serde_json::from_value(marked("instance-1", "10.1.0.11", "user.orbit.restricted"))
                .unwrap();
        let entry = ContainerEntry::new(
            &restricted,
            &cfg,
            None,
            "10.1.0.1".parse().unwrap(),
            "10.1.0.0/24".parse().unwrap(),
        );
        let next = snapshot.with(&restricted.id(), Some(entry));
        assert_eq!(
            next.list.sccache_peers[&"10.1.0.11".parse().unwrap()],
            Restricted
        );
        assert_eq!(next.list.sccache_peers.len(), 6);
    }

    #[test]
    fn builder_access_is_source_bound() {
        let peer = guest("instance-7", &["10.1.0.7"]);
        let owners = |listed: Value, build: Option<&Build>| {
            let owners = read(&[listed, peer.clone()], build);
            let list = OwnerList::from_claims(1, owners.claims());
            assert_eq!(list.owners, [("10.1.0.7".parse().unwrap(), 7)].into());
            list.builder
        };
        let live = || builder(BUILDER, ALIAS, &["10.1.0.4"]);
        assert_eq!(
            owners(live(), Some(&build())),
            Some("10.1.0.4".parse().unwrap())
        );
        assert_eq!(owners(live(), None), None, "no build is running");

        const OTHER: &str = "orbit-instance-ba9876543210";
        type Change = dyn Fn(&mut Value);
        let cases: &[(&str, &Change)] = &[
            ("a foreign project", &|c| c["project"] = json!("foreign")),
            ("another configured project", &|c| {
                c["project"] = json!("orbit-releases")
            }),
            ("another reserved name", &|c| {
                c["name"] = json!(format!("{BUILDER}-1"))
            }),
            ("an unreserved name", &|c| c["name"] = json!("app-build")),
            ("no mark", &|c| c["config"] = json!({})),
            ("another image's mark", &|c| {
                c["config"][instance_image::BUILDER_KEY] = json!(OTHER);
            }),
            ("a mark from a profile", &|c| {
                c["expanded_config"] = c["config"].take();
                c["config"] = json!({});
            }),
            ("a frozen container", &|c| c["status"] = json!("Frozen")),
            ("a stopped container", &|c| c["status"] = json!("Stopped")),
            ("a second address", &|c| {
                c["state"]["network"]["eth0"]["addresses"] = json!([
                    {"family": "inet", "address": "10.1.0.4"},
                    {"family": "inet", "address": "10.1.0.5"},
                ]);
            }),
            ("an address on a guest's own interface", &|c| {
                let eth0 = c["state"]["network"]["eth0"].take();
                c["state"]["network"] = json!({"eth0": {"addresses": []}, "docker0": eth0});
            }),
            ("a NIC on another bridge", &|c| {
                c["expanded_devices"]["eth0"]["network"] = json!("incusbr0");
            }),
        ];
        for (case, change) in cases {
            let mut listed = live();
            change(&mut listed);
            assert_eq!(owners(listed, Some(&build())), None, "{case}");
        }
        // Even a registered name must be one the image reserves.
        let forged = Build {
            name: "app-build".into(),
            ..build()
        };
        assert_eq!(
            owners(builder("app-build", ALIAS, &["10.1.0.4"]), Some(&forged)),
            None
        );
        // An address someone else claims too belongs to neither.
        let shared = read(&[live(), guest("other", &["10.1.0.4"])], Some(&build()));
        assert_eq!(OwnerList::from_claims(1, shared.claims()).builder, None);
    }

    #[test]
    fn builder_authority_ends_with_build() {
        let proxy = TestProxy::connected();
        let peer = guest("instance-7", &["10.1.0.7"]);
        let live = [builder(BUILDER, ALIAS, &["10.1.0.4"]), peer.clone()];
        let admit = || proxy.admit(BUILDER, ALIAS, soon(), || live.to_vec());
        let ended = |case: &str| {
            assert_eq!(proxy.identity("10.1.0.4"), Identity::Unknown, "{case}");
            assert_eq!(proxy.identity("10.1.0.7"), Identity::Instance(7), "{case}");
            // The container still runs with its mark and address, and a later guest takes that address.
            for next in [&live[0], &guest("other", &["10.1.0.4"])] {
                proxy.refresh(&[next.clone(), peer.clone()]).unwrap();
                assert_eq!(proxy.identity("10.1.0.4"), Identity::Unknown, "{case}");
                assert_eq!(proxy.identity("10.1.0.7"), Identity::Instance(7), "{case}");
            }
        };

        let access = admit().unwrap();
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Builder);
        assert!(admit().is_err(), "one build at a time");
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Builder);
        // An inventory read during the build but finished after it is discarded.
        let mut access = Some(access);
        proxy
            .publisher
            .publish(|| {
                let build = proxy.publisher.build().clone();
                prepare_snapshot(proxy.dir.path(), test_owner(), || {
                    let sampled = read(&live, build.as_ref());
                    assert!(sampled.claims().any(|c| c.1 == Some(Owner::Builder)));
                    drop(access.take());
                    Ok(sampled)
                })
            })
            .unwrap();
        ended("a late refresh");

        // The container's own lifecycle ends its ownership until an inventory proves it again, and leaves peers.
        let access = admit().unwrap();
        for action in ["instance-stopped", "instance-deleted", "instance-started"] {
            proxy
                .publisher
                .revoke(lifecycle(action, "orbit-instances", BUILDER))
                .unwrap();
            assert_eq!(proxy.identity("10.1.0.4"), Identity::Unknown, "{action}");
            assert_eq!(
                proxy.identity("10.1.0.7"),
                Identity::Instance(7),
                "{action}"
            );
            proxy.refresh(&live).unwrap();
            assert_eq!(proxy.identity("10.1.0.4"), Identity::Builder, "{action}");
        }
        // A lost subscription ends it at once, and only a fresh inventory of the live build restores it.
        proxy.disconnect();
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Unavailable);
        proxy.connect();
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Unavailable);
        proxy.refresh(&live).unwrap();
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Builder);
        proxy.disconnect();
        drop(access);
        proxy.connect();
        proxy.refresh(&live).unwrap();
        ended("a disconnect");

        // Partial setup: the container never gets one provable address.
        let error = proxy
            .admit(BUILDER, ALIAS, Instant::now(), || {
                vec![builder(BUILDER, ALIAS, &[]), peer.clone()]
            })
            .err()
            .unwrap();
        assert!(error.starts_with("image.builder_unadmitted"), "{error}");
        proxy.refresh(&live).unwrap();
        ended("a partial setup");

        // A build that panics unwinds through its access.
        let interrupted = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _access = admit().unwrap();
                    panic!("interrupted");
                })
                .join()
        });
        assert!(interrupted.is_err());
        ended("an interruption");

        // When the revocation cannot be written, nobody keeps an identity.
        let access = admit().unwrap();
        let marker = proxy.dir.path().join("owners.revision");
        fs::remove_file(&marker).unwrap();
        fs::create_dir(&marker).unwrap();
        drop(access);
        fs::remove_dir(&marker).unwrap();
        assert_eq!(proxy.identity("10.1.0.4"), Identity::Unavailable);
    }
}
