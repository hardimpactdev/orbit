//! The root agent is the only writer of bridge ownership facts.

use std::{
    collections::HashMap,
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
use orbit_proxy::{
    Ipv4Cidr,
    identity::{Owner, OwnerList},
};
use serde::Deserialize;
use serde_json::Value;

use super::{Config, Settings};
use crate::executor::{
    accounts,
    roles::{instance_image, instances},
};

/// Allow for cold Incus reads on hosts with many Instances.
const INCUS_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an image build waits for the subscription, a cold inventory and its container's DHCP lease.
const ADMIT_LIMIT: Duration = Duration::from_secs(120);
const ADMIT_PAUSE: Duration = Duration::from_secs(1);

pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/run").join(user)
}

/// The subscription is the sole authority for making a revision usable. The
/// writer lock orders Incus reads. The separate session lock lets cancellation
/// revoke a revision immediately, even during a blocking inventory read.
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
    fn changed(&self, owner: Option<Owner>) -> anyhow::Result<()> {
        self.0.revoke(owner)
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
    fn revoke(&self, owner: Option<Owner>) -> anyhow::Result<()> {
        let mut guard = self.session();
        // Without a subscription nothing is usable already.
        let Some(session) = guard.as_mut() else {
            return Ok(());
        };
        // Even a start with no previous address invalidates an in-flight read.
        session.token = Arc::new(());
        let Some(owner) = owner else {
            session.current = None;
            return Ok(());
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
        let result = inventory.and_then(|mut snapshot| {
            if let Some(session) = guard.as_mut()
                && token.is_some_and(|token| Arc::ptr_eq(&session.token, &token))
            {
                let marker = snapshot.commit()?;
                if snapshot.awaiting_address {
                    self.retry.notify_one();
                }
                session.current = Some((snapshot, marker));
            }
            Ok(())
        });
        if result.is_err() {
            if let Some(session) = guard.as_mut() {
                session.current = None;
            }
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
        if let Err(error) = self.0.revoke(Some(Owner::Builder)) {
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
    awaiting_address: bool,
}

impl Snapshot {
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

/// The owner a lifecycle event is about, or `None` when it could concern any address.
fn event_owner(event: &Value, projects: &[String], image: &str) -> Option<Owner> {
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
    if instance_image::reserved_alias(name, image).is_some() {
        return Some(Owner::Builder);
    }
    instances::container_instance(name).map(Owner::Instance)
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
                    match subscription.changed(event_owner(&event, &cfg.projects, &cfg.image)) {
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
    Ok(Snapshot {
        dir: dir.to_owned(),
        file,
        list: OwnerList::from_claims(marked.max(written), owners.claims),
        awaiting_address: owners.awaiting_address,
    })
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
    #[serde(default)]
    state: Value,
}

impl Container {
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

#[derive(Default)]
struct Owners {
    awaiting_address: bool,
    claims: Vec<(Ipv4Addr, Option<Owner>)>,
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
        // Keep frozen owners because the subscription does not refresh on thaw.
        let listed: Vec<Container> = client
            .query(
                "/1.0/instances?all-projects=true&recursion=2&filter=status%20ne%20Stopped",
                Instant::now() + INCUS_READ_TIMEOUT,
            )
            .map_err(|error| anyhow::anyhow!("{}", error.detail))?;
        Ok(Self::inventory(listed, cfg, build, gateway, subnet))
    }

    fn inventory(
        listed: Vec<Container>,
        cfg: &Config,
        build: Option<&Build>,
        bridge_gateway: Ipv4Addr,
        subnet: Ipv4Cidr,
    ) -> Self {
        let mut owners = Self::default();
        for container in listed {
            let ours = cfg.projects.contains(&container.project);
            let mut owner = if ours && build.is_some_and(|build| build.runs_in(&container)) {
                Some(Owner::Builder)
            } else {
                instances::container_instance(&container.name)
                    .filter(|_| ours)
                    .map(Owner::Instance)
            };
            let addresses = container.addresses(bridge_gateway, subnet, |_| true);
            if owner.is_some() && container.status == "Running" && addresses.is_empty() {
                owners.awaiting_address = true;
            }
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
            owners
                .claims
                .extend(addresses.into_iter().map(|address| (address, owner)));
        }
        owners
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
        Owners::inventory(
            serde_json::from_value(json!(listed)).unwrap(),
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

    fn lifecycle(action: &str, project: &str, name: &str) -> Option<Owner> {
        let event = json!({
            "project": project,
            "metadata": {
                "action": action,
                "source": format!("/1.0/instances/{name}?project={project}"),
            }
        });
        event_owner(&event, &["orbit-instances".into()], "orbit-instance")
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
                        assert_eq!(owners.awaiting_address, addresses.is_empty());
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
        assert!(session.changed(Some(Owner::Instance(8))).is_err());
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
            None,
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
        session.changed(Some(Owner::Instance(7))).unwrap();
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

    #[test]
    fn builder_access_is_source_bound() {
        let peer = guest("instance-7", &["10.1.0.7"]);
        let owners = |listed: Value, build: Option<&Build>| {
            let owners = read(&[listed, peer.clone()], build);
            let list = OwnerList::from_claims(1, owners.claims);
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
        assert_eq!(OwnerList::from_claims(1, shared.claims).builder, None);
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
                    assert!(sampled.claims.iter().any(|c| c.1 == Some(Owner::Builder)));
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
