//! The `:8319` model forwarder for macOS VMPal clones.
//!
//! Model and annotation requests share one identity. The Instance credential is checked
//! after the bridge peer resolves to that same live clone: a model request against the
//! node's own copy of the active credentials ([`orbit_ai_forwarder::Access`]), an annotation
//! request by the Hub. A first-start placeholder also needs an explicit unissued decision on
//! every request. The list of first-start clones contains no credentials and can only shrink.
//!
//! Model requests go straight to the AI router with the node's own key. The agent keeps the key
//! in memory and follows its access state also without a clone, so the first clone finds it.
//!
//! Create registers the address before installing model.env. A restart lists
//! VMPal clones and reads each status. Missing addresses are retried on demand.
//!
//! # Address and `pf`
//!
//! The forwarder binds `192.168.64.1:8319`, the host side of VMPal's `shared` NAT network (`vmnet`), which the clone
//! lifecycle pins. The `192.168.64.0/24` subnet is VMPal's default `vmnet` shared network; a host that moves it must
//! change [`BRIDGE`] with it. The standalone job watches macOS network changes.
//! The agent publishes ownership before admitting a guest and keeps both in-process listeners available
//! until a PID-specific probe confirms handover. Only shared-network guests can use the services.
//!
//! The state sync's wake only checks the listener.
//!
//! macOS needs no `pf` rule for this: `pf` is disabled by default and Orbit installs no anchor, so the clone's
//! connection to the bridge address reaches the listener out of the box. A host that enables `pf` with a default
//! `block in` must add `pass in on bridge100 proto tcp to 192.168.64.1 port { 8319, 3128 }`.

// On Linux this module builds only for its tests, which leaves the macOS-only entry points unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};

use anyhow::Context as _;
#[cfg(target_os = "macos")]
use orbit_agent::Uplink;
use orbit_ai_forwarder::codex_config as codex_config_for;
use orbit_ai_forwarder::{
    Access, BridgeState, CredentialClient, CredentialDecision, CredentialVerifier, Forwarder,
    InstanceCredential, PORT, PeerIdentity, Pending, Upstream, Upstreams, container_environment,
    is_placeholder_for, placeholder,
};
#[cfg(target_os = "macos")]
use orbit_ai_forwarder::{
    Connection, PermissionRefresh, connection_options, follow_access_over, node_proof,
};
#[cfg(target_os = "macos")]
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use tokio::sync::watch;
use zeroize::Zeroizing;

use super::vmpal::{self, BRIDGE};

/// The identity the Hub knows an Instance by.
pub(crate) fn identity(instance_id: u64) -> String {
    format!("instance-{instance_id}")
}

/// Whether `ip` is a clone: on the `shared` network and not the host's own bridge address.
pub(super) fn clone_peer(ip: IpAddr) -> bool {
    ip != BRIDGE && orbit_proxy::Ipv4Cidr::slash_24(BRIDGE).contains(ip)
}

// TODO: Remove this snapshot and the placeholder verifier once pre-upgrade clones are gone.
#[derive(Debug)]
struct PlaceholderCandidates {
    path: PathBuf,
    digests: BTreeMap<u64, [u8; 32]>,
}

impl PlaceholderCandidates {
    fn save(&self) -> anyhow::Result<()> {
        orbit_atomic_file::publish_file(&self.path, &serde_json::to_vec(&self.digests)?, 0o600)?;
        Ok(())
    }
}

type Address = Arc<OnceLock<IpAddr>>;

/// The Instances that exist on this node, and a counter that moves on every wake (a registration included).
#[derive(Debug)]
pub(crate) struct Clones {
    live: Mutex<BTreeMap<u64, Address>>,
    owners: Mutex<Option<Owners>>,
    legacy: Mutex<Option<PlaceholderCandidates>>,
    resolving: tokio::sync::Mutex<()>,
    wakes: watch::Sender<u64>,
}

/// Only the agent holds the current revision lock. Dropping it invalidates stale
/// claims even if a disk error prevents publication of a revocation.
#[derive(Debug)]
struct Owners {
    dir: PathBuf,
    file: orbit_atomic_file::Publish,
    marker: Option<std::fs::File>,
}

impl Owners {
    fn publish(&mut self, live: &BTreeMap<u64, Address>) -> anyhow::Result<()> {
        self.marker = None;
        let marker = self.dir.join("owners.revision");
        let revision = match std::fs::read_to_string(&marker) {
            Ok(value) => value
                .parse::<u64>()?
                .checked_add(1)
                .context("owner revision exhausted")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 1,
            Err(e) => return Err(e.into()),
        };
        let claims = live.iter().filter_map(|(&id, slot)| match slot.get()? {
            IpAddr::V4(ip) => Some((*ip, Some(orbit_proxy::identity::Owner::Instance(id)))),
            IpAddr::V6(_) => None,
        });
        let owners = orbit_proxy::identity::OwnerList::from_claims(revision, claims);
        self.file.write(&marker, revision.to_string().as_bytes())?;
        self.file
            .write(&self.dir.join("owners.json"), &serde_json::to_vec(&owners)?)?;
        let file = std::fs::File::open(marker)?;
        file.try_lock()?;
        self.marker = Some(file);
        Ok(())
    }
}

impl Clones {
    pub(super) fn publish_to(
        &self,
        dir: &Path,
        file: orbit_atomic_file::Publish,
    ) -> anyhow::Result<()> {
        *self.owners.lock().expect("owner publisher poisoned") = Some(Owners {
            dir: dir.into(),
            file,
            marker: None,
        });
        self.publish()
    }

    fn publish(&self) -> anyhow::Result<()> {
        let mut owners = self.owners.lock().expect("owner publisher poisoned");
        if let Some(owners) = owners.as_mut() {
            owners.publish(&self.live())?;
        }
        Ok(())
    }

    fn changed(&self) {
        if let Err(error) = self.publish() {
            tracing::error!(%error, "could not publish proxy owners");
        }
    }

    fn retire(&self, id: u64) {
        self.live().remove(&id);
        self.changed();
    }

    pub(super) fn new() -> Self {
        Self {
            live: Mutex::new(BTreeMap::new()),
            owners: Mutex::new(None),
            legacy: Mutex::new(None),
            resolving: tokio::sync::Mutex::new(()),
            wakes: watch::channel(0).0,
        }
    }

    fn live(&self) -> MutexGuard<'_, BTreeMap<u64, Address>> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn legacy(&self) -> MutexGuard<'_, Option<PlaceholderCandidates>> {
        self.legacy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn restore(
        &self,
        dir: &Path,
        host: &dyn vmpal::Host,
        seed: impl FnOnce() -> anyhow::Result<Zeroizing<String>>,
        check: impl Fn(&InstanceCredential) -> CredentialDecision,
    ) -> anyhow::Result<()> {
        // A retry after a failed startup list must finish before any create can proceed.
        let mut state = self.legacy();
        if state.is_some() {
            return Ok(());
        }
        let ids = vmpal::clone_instances(host).map_err(anyhow::Error::msg)?;
        let path = dir.join("legacy-model-clones.json");
        let digests = match std::fs::read(&path) {
            Ok(bytes) => {
                let mut saved: BTreeMap<u64, [u8; 32]> = serde_json::from_slice(&bytes)?;
                saved.retain(|id, _| ids.contains(id));
                saved
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && ids.is_empty() => {
                BTreeMap::new()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Pin the original placeholders once. A subsequent seed rotation must
                // neither invalidate a guest's key nor admit a newly derived one.
                let seed = seed()?;
                ids.iter()
                    .filter_map(|&id| {
                        let key = InstanceCredential::new(placeholder(&seed, &identity(id)));
                        // Verify is read-only. Keep an unresolved candidate across a Hub
                        // outage, but never authorize it without an explicit Unissued.
                        match check(&key) {
                            CredentialDecision::Unissued { instance_id, .. }
                                if u64::try_from(instance_id) == Ok(id) => {}
                            CredentialDecision::Unavailable => {}
                            _ => return None,
                        }
                        Some((id, Sha256::digest(key.expose().as_bytes()).into()))
                    })
                    .collect()
            }
            Err(error) => return Err(error.into()),
        };
        let snapshot = PlaceholderCandidates { path, digests };
        snapshot.save()?;
        for id in ids {
            self.register(id, vmpal::clone_address(host, id));
        }
        *state = Some(snapshot);
        Ok(())
    }

    fn forget_legacy(&self, id: u64) -> anyhow::Result<()> {
        let mut state = self.legacy();
        if let Some(snapshot) = state.as_mut()
            && let Some(digest) = snapshot.digests.remove(&id)
            && let Err(error) = snapshot.save()
        {
            // Keep the pending removal retryable. A revoked clone has no live address.
            snapshot.digests.insert(id, digest);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn register(&self, instance_id: u64, address: Option<IpAddr>) {
        let slot = Arc::new(OnceLock::new());
        if let Some(ip) = address.filter(|ip| clone_peer(*ip)) {
            let _ = slot.set(ip);
        }
        self.live().insert(instance_id, slot);
        self.changed();
        self.wake();
    }

    /// Recheck the services listener.
    pub(crate) fn wake(&self) {
        self.wakes.send_modify(|count| *count += 1);
    }

    /// Retire the address even if a concurrent status lookup is still in flight.
    pub(crate) fn revoke(&self, instance_id: u64) {
        self.retire(instance_id);
        if let Err(error) = self.forget_legacy(instance_id) {
            tracing::error!(%error, "could not retire legacy model identity");
        }
    }

    fn matches_candidate(&self, id: u64, credential: &InstanceCredential) -> bool {
        let digest: [u8; 32] = Sha256::digest(credential.expose().as_bytes()).into();
        self.legacy()
            .as_ref()
            .is_some_and(|s| s.digests.get(&id) == Some(&digest))
    }

    async fn resolve_missing(&self, read: impl Fn(u64) -> Option<IpAddr> + Send + 'static) -> bool {
        // Coalesce concurrent misses. A late read only fills the original registration's slot.
        if self.live().values().any(|slot| slot.get().is_none()) {
            let _guard = self.resolving.lock().await;
            let missing: Vec<_> = self
                .live()
                .iter()
                .filter(|(_, slot)| slot.get().is_none())
                .map(|(&id, slot)| (id, Arc::clone(slot)))
                .collect();
            if missing.is_empty() {
                return true;
            }
            // The checks socket has a deadline. A cancelled lookup must not
            // fill a slot without publishing the corresponding address.
            let Ok(resolved) = tokio::task::spawn_blocking(move || {
                missing
                    .into_iter()
                    .filter_map(|(id, slot)| {
                        let ip = read(id).filter(|ip| clone_peer(*ip))?;
                        Some((slot, ip))
                    })
                    .collect::<Vec<_>>()
            })
            .await
            else {
                return false;
            };
            if !resolved.is_empty() {
                for (slot, ip) in resolved {
                    let _ = slot.set(ip);
                }
                self.changed();
            }
        }
        true
    }

    async fn peer(
        &self,
        ip: IpAddr,
        read: impl Fn(u64) -> Option<IpAddr> + Send + 'static,
    ) -> PeerIdentity {
        if !clone_peer(ip) {
            return PeerIdentity::Unknown;
        }
        if !self.resolve_missing(read).await {
            return PeerIdentity::Unavailable;
        }
        let live = self.live();
        let mut owners = live.iter().filter(|(_, slot)| slot.get() == Some(&ip));
        match (owners.next(), owners.next()) {
            (Some((&id, _)), None) => PeerIdentity::Container(identity(id)),
            _ => PeerIdentity::Unknown,
        }
    }

    #[cfg(test)]
    fn admits(&self, name: &str) -> bool {
        self.live().keys().any(|&id| identity(id) == name)
    }

    pub(super) fn wakes(&self) -> watch::Receiver<u64> {
        self.wakes.subscribe()
    }
}

static CLONES: LazyLock<Arc<Clones>> = LazyLock::new(|| Arc::new(Clones::new()));

/// The AI router with this node's key, and the Instance credentials it admits for it.
static ACCESS: LazyLock<Arc<Access>> = LazyLock::new(Arc::default);

/// Whether this node sends model requests straight to the AI router now.
pub(crate) fn direct_ready() -> bool {
    *ACCESS.ready().borrow()
}

/// Recheck the services listener after a network or agent state change.
pub(crate) fn wake() {
    CLONES.wake();
}

/// The `instance_id` of an order's params.
fn instance_id(params: &Value) -> Option<u64> {
    params.get("instance_id")?.as_u64()
}

/// The base URL a clone's model clients use.
fn base_url() -> String {
    format!("http://{BRIDGE}:{PORT}")
}

/// Codex's provider configuration for a clone: the `orbit` provider at the bridge forwarder. It holds no secret.
pub(crate) fn codex_config() -> String {
    codex_config_for(BRIDGE)
}

fn admit_in(
    clones: &Clones,
    instance_id: u64,
    address: Option<&str>,
    fetch: impl FnOnce(i64) -> CredentialDecision,
) -> Result<Zeroizing<String>, String> {
    let id = i64::try_from(instance_id).map_err(|_| "invalid Instance id")?;
    let CredentialDecision::Issued {
        instance_id: owner,
        credential,
        ..
    } = fetch(id)
    else {
        return Err("Hub did not issue an Instance credential".into());
    };
    if owner != id || !is_placeholder_for(credential.expose().as_bytes(), &identity(instance_id)) {
        return Err("invalid Hub credential for Instance".into());
    }
    clones
        .forget_legacy(instance_id)
        .map_err(|_| "cannot retire legacy identity")?;
    clones.register(instance_id, address.and_then(|s| s.parse().ok()));
    let model = Zeroizing::new(container_environment(BRIDGE, credential.expose()));
    // The guest's only door to the host's Orbit services, and so to Hub. It is no credential. Sized up front, so no
    // copy of the credential is left in a freed buffer.
    let services = format!("ORBIT_SERVICES_URL={}\n", base_url());
    let mut env = Zeroizing::new(String::with_capacity(model.len() + services.len()));
    env.push_str(&model);
    env.push_str(&services);
    Ok(env)
}

/// Called on the blocking order worker inside the model phase.
pub(crate) fn admit(
    client: &CredentialClient,
    instance_id: u64,
    address: Option<&str>,
) -> Result<Zeroizing<String>, String> {
    admit_in(&CLONES, instance_id, address, |id| {
        tokio::runtime::Handle::current().block_on(client.fetch(id))
    })
}

/// Applies a clone lifecycle outcome to the forwarder registry.
///
/// A created clone already holds its model files and its admission ([`admit`]); its output gets only
/// `ai_router: {base_url}`, so the credential never reaches the Operation's output. A failed create revokes the
/// admission, because the lifecycle already removed the clone. A destroy revokes it whatever the outcome, so a clone
/// that could not be deleted still stops reaching the Hub.
pub(crate) fn settle(
    clones: &Clones,
    kind: &str,
    params: &Value,
    outcome: Result<Value, ActionError>,
) -> Result<Value, ActionError> {
    let Some(id) = instance_id(params) else {
        return outcome;
    };
    match (kind, outcome) {
        (action::INSTANCE_CREATE, Ok(mut output)) => {
            if let Some(object) = output.as_object_mut() {
                object.insert("ai_router".into(), json!({"base_url": base_url()}));
            }
            Ok(output)
        }
        (action::INSTANCE_WAKE | action::INSTANCE_WAKE_TASK, Ok(output)) => {
            let address = output["address"].as_str().and_then(|ip| ip.parse().ok());
            clones.register(id, address);
            Ok(output)
        }
        (action::INSTANCE_SLEEP | action::INSTANCE_SLEEP_FROZEN, Ok(output)) => {
            // VMPal released the address, but the guest and its credential survive.
            clones.retire(id);
            Ok(output)
        }
        (action::INSTANCE_WAKE | action::INSTANCE_WAKE_TASK, Err(error)) => {
            clones.retire(id);
            Err(error)
        }
        (action::INSTANCE_CREATE | action::INSTANCE_DESTROY, outcome) => {
            clones.revoke(id);
            outcome
        }
        (_, outcome) => outcome,
    }
}

/// Runs a clone lifecycle order and settles its outcome on the node's registry ([`settle`]).
pub(crate) fn run_order(
    kind: &str,
    params: &Value,
    run: impl FnOnce() -> Result<Value, ActionError>,
) -> Result<Value, ActionError> {
    run_order_in(&ACCESS, &CLONES, kind, params, run)
}

/// A destroy ends the clone's credential and its bridge address before anything that can wait for the VM or fail. Only
/// a create that succeeded gives a clone access again.
fn run_order_in(
    access: &Access,
    clones: &Clones,
    kind: &str,
    params: &Value,
    run: impl FnOnce() -> Result<Value, ActionError>,
) -> Result<Value, ActionError> {
    let clone = instance_id(params).and_then(|id| Some((id, i64::try_from(id).ok()?)));
    if kind == action::INSTANCE_DESTROY
        && let Some((clone, id)) = clone
    {
        access.evict(id);
        clones.revoke(clone);
    }
    let outcome = settle(clones, kind, params, run());
    if kind == action::INSTANCE_CREATE
        && outcome.is_ok()
        && let Some((_, id)) = clone
    {
        access.readmit(id);
    }
    outcome
}

pub(crate) fn restore(
    dir: &Path,
    host: &dyn vmpal::Host,
    nkey: &Path,
    client: &CredentialClient,
) -> anyhow::Result<()> {
    CLONES.restore(
        dir,
        host,
        || crate::credentials::nats_seed(nkey).map(Zeroizing::new),
        |key| tokio::runtime::Handle::current().block_on(client.check(key)),
    )
}

/// Remove with the first-start snapshot after the last pre-upgrade VM is destroyed.
/// A wrong key for an issued Instance is never a placeholder, even after reissue.
struct MacCredentials<H> {
    hub: H,
    clones: Arc<Clones>,
}

impl<H: CredentialVerifier> CredentialVerifier for MacCredentials<H> {
    fn verify<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
        Box::pin(async move {
            let decision = self.hub.verify(credential).await;
            if let CredentialDecision::Unissued {
                instance_id,
                guarded,
            } = decision
                && credential.instance_id() == Some(instance_id)
                && let Ok(id) = u64::try_from(instance_id)
                && self.clones.matches_candidate(id, credential)
            {
                return CredentialDecision::Verified {
                    instance_id,
                    guarded,
                };
            }
            decision
        })
    }
}

/// The node's own answer, with the first-start placeholders as in [`MacCredentials`].
struct MacUpstreams {
    access: Arc<Access>,
    clones: Arc<Clones>,
}

impl Upstreams for MacUpstreams {
    fn upstream<'a>(&'a self, credential: &'a InstanceCredential) -> Pending<'a, Upstream> {
        let upstream = Access::upstream(&self.access, credential, |id| {
            u64::try_from(id).is_ok_and(|id| self.clones.matches_candidate(id, credential))
        });
        Box::pin(std::future::ready(upstream))
    }
}

type ReadAddress = Arc<dyn Fn(u64) -> Option<IpAddr> + Send + Sync>;

fn peer_resolver(
    clones: Arc<Clones>,
    address: ReadAddress,
) -> impl Fn(IpAddr) -> orbit_ai_forwarder::PeerLookup {
    move |ip| {
        let peers = Arc::clone(&clones);
        let address = Arc::clone(&address);
        Box::pin(async move { peers.peer(ip, move |id| address(id)).await })
    }
}

/// What the forwarder needs to reach the Hub.
pub(crate) struct Settings {
    #[cfg(target_os = "macos")]
    pub(crate) state: PathBuf,
    pub(crate) address: ReadAddress,
    pub(crate) seed: Zeroizing<String>,
    #[cfg(target_os = "macos")]
    pub(crate) seal: Arc<SealKey>,
    /// Wakes the state report when [`direct_ready`] changed.
    #[cfg(target_os = "macos")]
    pub(crate) changed: Arc<tokio::sync::Notify>,
    /// Who the agent is on NATS.
    pub(crate) node: String,
    pub(crate) nats_url: String,
    pub(crate) subject_prefix: String,
}

/// The in-process services door, which covers the bridge while the standalone one is not up. It holds the agent's own
/// memory, so it needs no checks socket. The peer lookup already requires the clone's address.
fn in_process(
    credentials: impl CredentialVerifier + 'static,
    upstreams: MacUpstreams,
    policies: &Path,
    proof: &str,
) -> anyhow::Result<Forwarder> {
    let access = Arc::clone(&upstreams.access);
    let (policies, proof) = (policies.to_owned(), proof.to_owned());
    Forwarder::new(credentials, upstreams, move || {
        let (heard, policies, proof) = (access.origin(), policies.clone(), proof.clone());
        Box::pin(async move {
            Some(BridgeState {
                models: true,
                origin: crate::proxy_checks::hub_origin(heard, &policies).await,
                proof,
            })
        })
    })
}

/// Follows the node's access to the AI router and serves the bridge for as long as the agent runs.
///
/// Only the agent holds the credentials used to follow it and to verify requests.
#[cfg(target_os = "macos")]
pub(crate) async fn run(settings: Settings) {
    if let Err(error) = supervise(settings, &CLONES).await {
        tracing::error!(%error, "model forwarder stopped");
    }
}

#[cfg(target_os = "macos")]
async fn supervise(settings: Settings, clones: &'static Arc<Clones>) -> anyhow::Result<()> {
    let (hub, connection) = over_nats(&settings).await?;
    serve(settings, clones, hub, connection).await
}

/// The forwarder's own NATS connection, beside the agent's.
#[cfg(target_os = "macos")]
async fn over_nats(settings: &Settings) -> anyhow::Result<(Uplink, Connection)> {
    let refresh = Arc::<PermissionRefresh>::default();
    let (options, connection) = connection_options(
        settings.seed.as_str().to_owned(),
        &settings.node,
        Arc::clone(&refresh),
    );
    let client = options
        .connect(&settings.nats_url)
        .await
        .context("connect the model forwarder to NATS")?;
    refresh.attach(&client);
    let hub = Uplink::over_nats(client, &settings.subject_prefix, &settings.node);
    Ok((hub, connection))
}

/// Serves the bridge with what the Hub says over `hub`, whose state `connection` tells.
#[cfg(target_os = "macos")]
async fn serve(
    settings: Settings,
    clones: &'static Arc<Clones>,
    hub: Uplink,
    connection: Connection,
) -> anyhow::Result<()> {
    let seed = settings.seed.as_str();
    let proof = node_proof(
        &nkeys::KeyPair::from_seed(seed)?,
        &settings.subject_prefix,
        &settings.node,
    )?;
    let policy_connection = connection.clone();
    let policy =
        |directory| crate::egress_policy::follow(hub.clone(), policy_connection, directory);
    let open = |sealed: &str| crate::credentials::open_text(&settings.seal, sealed);
    let access = follow_access_over(&hub, connection, &ACCESS, &open);
    let ready = async {
        let mut ready = ACCESS.ready();
        while ready.changed().await.is_ok() {
            settings.changed.notify_one();
        }
    };
    let upstreams = || MacUpstreams {
        access: Arc::clone(&ACCESS),
        clones: Arc::clone(clones),
    };
    let credentials = || MacCredentials {
        hub: CredentialClient::over(hub.clone()),
        clones: Arc::clone(clones),
    };
    let fallback = |policies: &Path| {
        Ok(
            in_process(credentials(), upstreams(), policies, &proof)?.with_peer_identity(
                peer_resolver(Arc::clone(clones), Arc::clone(&settings.address)),
            ),
        )
    };
    let read = Arc::clone(&settings.address);
    let checks = |listener, policies| {
        let checks = crate::proxy_checks::Checks {
            credentials: credentials(),
            upstreams: upstreams(),
            origin: crate::proxy_checks::origin(Arc::clone(&ACCESS), policies),
            active: move || {
                let address = Arc::clone(&read);
                async move { clones.resolve_missing(move |id| address(id)).await }
            },
        };
        checks.serve(listener)
    };
    tokio::select! {
        result = access => result.context("the model access follower ended"),
        () = ready => anyhow::bail!("the model access state ended"),
        result = super::proxy_job::manage(&settings.state, clones, &proof, checks, policy, fallback) => result,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use vmpal::fake::{FakeHost, FakeOrigin, ok, services};

    const SEED: &str = "SUAEXAMPLEEXAMPLEEXAMPLE";

    fn seed() -> anyhow::Result<Zeroizing<String>> {
        Ok(Zeroizing::new(SEED.into()))
    }

    const KEY: &str = "instance-7.AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    fn issued(id: i64) -> CredentialDecision {
        CredentialDecision::Issued {
            instance_id: id,
            credential: InstanceCredential::new(KEY.into()),
            guarded: false,
        }
    }

    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 64, 9));
    const STATUS: &str = r#"{"state":"running","vm":{"internetAddress":"192.168.64.9"}}"#;

    fn create(
        host: &FakeHost,
        clones: &Clones,
        fetch: fn(i64) -> CredentialDecision,
    ) -> Result<Value, ActionError> {
        let origin = FakeOrigin::default();
        let mut services = services(&origin);
        let model = |id, address: Option<&str>| {
            admit_in(clones, id, address, fetch).map(|env| vmpal::ModelFiles {
                env,
                codex_config: codex_config(),
            })
        };
        services.model = &model;
        host.answer("status", ok(STATUS));
        vmpal::create_guest(
            host,
            &services,
            &json!({
                "instance_id":7,"vm_template":{"name":"mac-base"},
                "conn":{"listen":"10.44.0.5","port":41000,"label":"x.shop","title":"Shop"}
            }),
        )
    }

    #[tokio::test]
    async fn mac_credential_create_fetches_and_installs_the_hub_credential() {
        let home = tempfile::tempdir().unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.guest_home = Some(home.path().into());
        let clones = Clones::new();
        let output = create(&host, &clones, |id| {
            assert_eq!(id, 7);
            issued(id)
        })
        .unwrap();
        assert_eq!(output["address"], IP.to_string());
        assert!(!output.to_string().contains(KEY));
        let env = std::fs::read_to_string(home.path().join(".config/orbit/model.env")).unwrap();
        assert!(env.contains(&format!("ROUTER_TOKEN={KEY}\n")));
        assert!(!env.contains(SEED));
        assert_eq!(
            clones.peer(IP, |_| panic!("already known")).await,
            PeerIdentity::Container(identity(7))
        );
    }

    #[test]
    fn mac_credential_fetch_failure_rolls_back_in_model_phase() {
        let host = FakeHost::with_template("mac-base");
        let clones = Clones::new();
        let error = create(&host, &clones, |_| CredentialDecision::Unavailable).unwrap_err();
        assert_eq!(error.phase(), Some("model"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(host.copies.borrow().is_empty());
        assert!(!clones.admits("instance-7"));
    }

    fn inventory() -> FakeHost {
        let host = FakeHost::with_template("orbit-task-7");
        host.answer("status", ok(STATUS));
        host
    }

    #[tokio::test]
    async fn mac_credential_restart_recovers_addresses_from_vmpal() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Clones::new();
        let host = inventory();
        clones
            .restore(dir.path(), &host, seed, |_| unissued())
            .unwrap();
        assert_eq!(host.words(), ["list", "status"]);
        assert_eq!(
            clones.peer(IP, |_| panic!("already resolved")).await,
            PeerIdentity::Container(identity(7))
        );
    }

    #[tokio::test]
    async fn mac_credential_unknown_address_is_refused_until_read() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Clones::new();
        let host = FakeHost::with_template("orbit-task-7");
        host.answer("status", Err("not ready".into()));
        clones
            .restore(dir.path(), &host, seed, |_| unissued())
            .unwrap();
        assert!(clones.admits("instance-7"));
        assert_eq!(
            clones.peer(BRIDGE.into(), |_| panic!("not a guest")).await,
            PeerIdentity::Unknown
        );
        assert_eq!(clones.peer(IP, |_| None).await, PeerIdentity::Unknown);
        assert_eq!(
            clones
                .peer(IP, |id| vmpal::clone_address(&inventory(), id))
                .await,
            PeerIdentity::Container(identity(7))
        );
        assert_eq!(
            clones.peer(IP, |_| panic!("already resolved")).await,
            PeerIdentity::Container(identity(7))
        );
    }

    struct Hub(fn() -> CredentialDecision);
    impl CredentialVerifier for Hub {
        fn verify<'a>(&'a self, _: &'a InstanceCredential) -> Pending<'a, CredentialDecision> {
            Box::pin(async { (self.0)() })
        }
    }

    fn unissued() -> CredentialDecision {
        CredentialDecision::Unissued {
            instance_id: 7,
            guarded: false,
        }
    }

    fn verified() -> CredentialDecision {
        CredentialDecision::Verified {
            instance_id: 7,
            guarded: false,
        }
    }

    /// The node's copy of the Hub's record, reduced to the same answer, without a router key.
    struct Node(Arc<Clones>, fn() -> CredentialDecision);
    impl Upstreams for Node {
        fn upstream<'a>(&'a self, key: &'a InstanceCredential) -> Pending<'a, Upstream> {
            Box::pin(async {
                let hub = MacCredentials {
                    hub: Hub(self.1),
                    clones: Arc::clone(&self.0),
                };
                match hub.verify(key).await {
                    CredentialDecision::Verified { .. } => Upstream::Unrouted,
                    decision => Upstream::Refused(decision),
                }
            })
        }
    }

    // Exercise both real HTTP entry points. Without a router key or a Hub address, an
    // authenticated request stops there without contacting an upstream.
    async fn request(
        clones: &Arc<Clones>,
        key: &str,
        decision: fn() -> CredentialDecision,
        status: u16,
        code: &str,
    ) {
        request_from(clones, IP, key, decision, status, code).await;
    }

    async fn request_from(
        clones: &Arc<Clones>,
        ip: IpAddr,
        key: &str,
        decision: fn() -> CredentialDecision,
        status: u16,
        code: &str,
    ) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let forwarder = Forwarder::new(
            MacCredentials {
                hub: Hub(decision),
                clones: Arc::clone(clones),
            },
            Node(Arc::clone(clones), decision),
            || {
                Box::pin(std::future::ready(Some(BridgeState {
                    models: true,
                    origin: None,
                    proof: "proof".into(),
                })))
            },
        )
        .unwrap();
        let resolve = peer_resolver(Arc::clone(clones), Arc::new(|_| None));
        let forwarder = forwarder.with_peer_identity(move |_| resolve(ip));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(forwarder.serve(listener, |_| true));
        for path in ["/v1/models", "/api/v1/annotations"] {
            let mut guest = TcpStream::connect(address).await.unwrap();
            guest.write_all(format!("GET {path} HTTP/1.1\r\nHost: bridge\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            guest.read_to_string(&mut response).await.unwrap();
            let expected = if code == "authenticated" {
                if path == "/v1/models" {
                    "model_router_unavailable"
                } else {
                    "model_relay_unavailable"
                }
            } else {
                code
            };
            assert!(
                response.starts_with(&format!("HTTP/1.1 {status} ")) && response.contains(expected),
                "{path} {response}"
            );
        }
        task.abort();
    }

    #[tokio::test]
    async fn mac_credential_binds_key_to_the_clone_address() {
        let clones = Arc::new(Clones::new());
        clones.register(7, Some(IP));
        request(&clones, KEY, verified, 503, "authenticated").await;
        request(
            &clones,
            KEY,
            || CredentialDecision::Unavailable,
            503,
            "model_credentials_unavailable",
        )
        .await;
        clones.register(8, Some(IP));
        request(&clones, KEY, verified, 403, "model_peer_unknown").await;
    }

    #[tokio::test]
    async fn mac_credential_other_clone_key_is_mismatch() {
        let clones = Arc::new(Clones::new());
        clones.register(7, Some("192.168.64.8".parse().unwrap()));
        clones.register(8, Some(IP));
        request(
            &clones,
            KEY,
            || panic!("peer checked first"),
            403,
            "model_key_mismatch",
        )
        .await;
    }

    #[tokio::test]
    async fn mac_credential_revoked_key_is_revoked() {
        let clones = Arc::new(Clones::new());
        clones.register(7, Some(IP));
        request(
            &clones,
            KEY,
            || CredentialDecision::Revoked,
            401,
            "model_key_revoked",
        )
        .await;
    }

    #[tokio::test]
    async fn mac_credential_reused_key_after_destroy_is_refused() {
        let clones = Arc::new(Clones::new());
        clones.register(7, Some(IP));
        settle(
            &clones,
            action::INSTANCE_DESTROY,
            &json!({"instance_id":7}),
            created(),
        )
        .unwrap();
        request(&clones, KEY, verified, 403, "model_peer_unknown").await;
        clones.register(8, Some(IP));
        request(&clones, KEY, verified, 403, "model_key_mismatch").await;
    }

    /// A state of clone 7 as the Hub sends it to a node with a router key.
    fn access_state(revision: u64) -> orbit_ai_forwarder::AccessState {
        orbit_ai_forwarder::AccessState {
            version: orbit_ai_forwarder::AccessVersion {
                hub: uuid::Uuid::nil(),
                revision,
            },
            origin: None,
            router: Some(orbit_ai_forwarder::SealedRouter {
                url: "https://router.test".into(),
                sealed_key: "synthetic".into(),
            }),
            router_pending: false,
            credentials: [(
                7,
                orbit_ai_forwarder::HeldCredential {
                    digest: InstanceCredential::new(KEY.into()).digest(),
                },
            )]
            .into(),
            unissued: BTreeMap::new(),
            instances: [7].into(),
        }
    }

    fn open(sealed: &str) -> Option<String> {
        Some(sealed.to_owned())
    }

    /// VMPal can wait for the VM's lock or a slow deletion. The clone is out before that starts, and stays out when the
    /// deletion fails.
    #[test]
    fn mac_credential_ends_before_the_destroy_runs_and_stays_ended_when_it_fails() {
        let (access, clones) = (Access::default(), Clones::new());
        let key = InstanceCredential::new(KEY.into());
        let admitted = || matches!(access.upstream(&key, |_| false), Upstream::Direct(_));
        let refused =
            || access.upstream(&key, |_| false) == Upstream::Refused(CredentialDecision::Revoked);
        assert!(access.replace(access_state(1), &open));
        clones.register(7, Some(IP));
        assert!(admitted());
        let params = json!({"instance_id": 7});
        let run = |kind, outcome: fn() -> Result<Value, ActionError>| {
            run_order_in(&access, &clones, kind, &params, outcome)
        };
        run_order_in(&access, &clones, action::INSTANCE_DESTROY, &params, || {
            assert!(refused());
            assert!(!clones.admits("instance-7"));
            failed()
        })
        .unwrap_err();
        // The Hub still records the clone. Neither its state nor a wake lets it in again.
        access.replace(access_state(2), &open);
        run(action::INSTANCE_WAKE, || Ok(json!({"address": IP}))).unwrap();
        assert!(refused());
        run(action::INSTANCE_CREATE, failed).unwrap_err();
        assert!(refused());
        run(action::INSTANCE_CREATE, created).unwrap();
        assert!(admitted());
    }

    #[tokio::test]
    async fn mac_credential_direct_way_takes_a_placeholder_only_while_the_hub_lists_it() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Arc::new(Clones::new());
        clones
            .restore(dir.path(), &inventory(), seed, |_| unissued())
            .unwrap();
        let node = MacUpstreams {
            access: Arc::default(),
            clones: Arc::clone(&clones),
        };
        let legacy = InstanceCredential::new(placeholder(SEED, "instance-7"));
        let forged = InstanceCredential::new(placeholder("other seed", "instance-7"));
        assert_eq!(
            node.upstream(&legacy).await,
            Upstream::Refused(CredentialDecision::Unavailable)
        );
        let mut state = access_state(1);
        state.credentials.clear();
        state.unissued.insert(7, true);
        node.access.replace(state, &open);
        let answer = node.upstream(&legacy).await;
        assert!(matches!(answer, Upstream::Direct(_)));
        let unknown = Upstream::Refused(CredentialDecision::Unknown);
        assert_eq!(node.upstream(&forged).await, unknown);
        // The Hub issued a credential since.
        node.access.replace(access_state(2), &open);
        assert_eq!(node.upstream(&legacy).await, unknown);
    }

    /// Over the message bus a clone's key counts for as long as the Hub has it: the Mac reads the access again after a notice, and
    /// after one that it missed while its connection was away. It admits nobody meanwhile.
    #[tokio::test]
    async fn mac_model_access_over_the_bus_follows_notices_and_missed_ones() {
        use crate::test_bus::{Line, eventually, logs};
        use orbit_ai_forwarder::{Notice, follow_access_over};
        use orbit_proto::ask;

        let (log, _logging) = logs();
        let mut line = Line::start().await;
        let current = Arc::new(Mutex::new(access_state(1)));
        let hub = Arc::clone(&current);
        let answer = move |_: &[u8]| Ok(serde_json::to_vec(&*hub.lock().unwrap()).unwrap());
        line.answer(ask::MODEL_ACCESS, answer).await;
        let node = MacUpstreams {
            access: Arc::default(),
            clones: Arc::new(Clones::new()),
        };
        let (access, uplink, connection) =
            (Arc::clone(&node.access), line.uplink(), line.connection());
        tokio::spawn(async move { follow_access_over(&uplink, connection, &access, &open).await });
        let key = InstanceCredential::new(KEY.into());
        let admits = || {
            let answer = futures::FutureExt::now_or_never(node.upstream(&key)).unwrap();
            matches!(answer, Upstream::Direct(_))
        };
        let revoked = |revision| {
            let mut state = access_state(revision);
            state.credentials.clear();
            state
        };
        eventually("the first access", admits).await;
        *current.lock().unwrap() = revoked(2);
        line.notify(Notice::ModelAccess).await;
        eventually("the noticed revocation", || !admits()).await;
        *current.lock().unwrap() = access_state(3);
        line.notify(Notice::ModelAccess).await;
        eventually("the noticed reissue", admits).await;

        line.cut().await;
        eventually("nobody while away", || !admits()).await;
        *current.lock().unwrap() = access_state(4);
        line.mend().await;
        eventually("the Hub's access again", admits).await;
        line.cut().await;
        eventually("nobody while away", || !admits()).await;
        *current.lock().unwrap() = revoked(5);
        let ready = node.access.ready();
        line.mend().await;
        eventually("the missed revocation", || *ready.borrow()).await;
        assert!(!admits());
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert!(!logged.is_empty() && !logged.contains(KEY));
    }

    async fn serve(door: Forwarder, clones: &Arc<Clones>) -> std::net::SocketAddr {
        let resolve = peer_resolver(Arc::clone(clones), Arc::new(|_| None));
        let door = door.with_peer_identity(move |_| resolve(IP));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(door.serve(listener, |_| true));
        address
    }

    /// This agent on a Mac that just started, beside a Hub at `60f6ad36`, behind its in-process door and behind the
    /// standalone door of that release, which runs until its replacement is ready. Until the Hub names its origin, its
    /// address for the annotations comes from the internet policy.
    #[tokio::test]
    async fn mac_agent_serves_its_own_door_and_the_previous_one_beside_the_previous_hub() {
        use crate::proxy_checks::testing::{
            self, PreviousDoor, Site, annotation, model, revoked_model,
        };

        let (router, hub, next) = (
            Site::start().await,
            Site::start().await,
            Site::start().await,
        );
        let dir = tempfile::tempdir().unwrap();
        let policy = json!({"revision": 1, "origin": hub.address, "instances": {}});
        std::fs::write(dir.path().join("egress.json"), policy.to_string()).unwrap();
        let clones = Arc::new(Clones::new());
        clones.register(7, Some(IP));
        let access = Arc::<Access>::default();
        assert!(access.replace(
            testing::previous_state(router.address, None),
            &testing::open
        ));
        let credentials = || MacCredentials {
            hub: Hub(verified),
            clones: Arc::clone(&clones),
        };
        let upstreams = || MacUpstreams {
            access: Arc::clone(&access),
            clones: Arc::clone(&clones),
        };
        let checks = crate::proxy_checks::Checks {
            credentials: credentials(),
            upstreams: upstreams(),
            origin: crate::proxy_checks::origin(Arc::clone(&access), dir.path().to_owned()),
            active: || std::future::ready(true),
        };
        let socket = dir.path().join("checks.sock");
        tokio::spawn(checks.serve(tokio::net::UnixListener::bind(&socket).unwrap()));
        let own = in_process(credentials(), upstreams(), dir.path(), "signed").unwrap();
        let previous = PreviousDoor(socket).open(dir.path().to_owned(), "signed");
        let doors = [serve(own, &clones).await, serve(previous, &clones).await];

        for door in doors {
            model(door, 'A', &router).await;
            annotation(door, 'A', &hub, "signed").await;
        }
        assert!(access.apply(testing::previous_issued(), &testing::open));
        for door in doors {
            model(door, 'B', &router).await;
        }
        assert!(access.apply(testing::revoked(), &testing::open));
        for door in doors {
            revoked_model(door, 'B').await;
        }
        let named = testing::previous_state(router.address, Some(next.address));
        assert!(access.replace(named, &testing::open));
        for door in doors {
            annotation(door, 'A', &next, "signed").await;
        }
    }

    /// A rollback puts the previous agent back first, so this release's standalone door asks that agent for a while.
    #[tokio::test]
    async fn mac_door_serves_beside_an_agent_of_the_previous_release() {
        use crate::proxy_checks::{
            Agent,
            testing::{self, Site, annotation, model},
        };

        let (router, hub) = (Site::start().await, Site::start().await);
        let dir = tempfile::tempdir().unwrap();
        let clones = Arc::new(Clones::new());
        clones.register(7, Some(IP));
        let socket = dir.path().join("checks.sock");
        testing::previous_agent(
            tokio::net::UnixListener::bind(&socket).unwrap(),
            &format!("http://{}/router", router.address),
            "node-secret",
            Some(hub.address),
        );
        let (agent, policies) = (Agent(socket), dir.path().to_owned());
        let door = Forwarder::new(agent.clone(), agent.clone(), move || {
            let (agent, policies) = (agent.clone(), policies.clone());
            Box::pin(async move { agent.bridge_state(&policies, "signed".into()).await })
        });
        let door = serve(door.unwrap(), &clones).await;
        model(door, 'A', &router).await;
        annotation(door, 'A', &hub, "signed").await;
    }

    #[tokio::test]
    async fn mac_credential_legacy_clone_keeps_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        Clones::new()
            .restore(dir.path(), &inventory(), seed, |_| unissued())
            .unwrap();
        let clones = Arc::new(Clones::new());
        clones
            .restore(
                dir.path(),
                &inventory(),
                || panic!("must not read the rotated seed"),
                |_| panic!("already classified"),
            )
            .unwrap();
        let key = placeholder(SEED, "instance-7");
        request(
            &clones,
            &key,
            || CredentialDecision::Unavailable,
            503,
            "model_credentials_unavailable",
        )
        .await;
        request(&clones, &key, unissued, 503, "authenticated").await;
        request(
            &clones,
            &key,
            || CredentialDecision::Revoked,
            401,
            "model_key_revoked",
        )
        .await;
        clones.revoke(7);
        let restarted = Arc::new(Clones::new());
        restarted
            .restore(dir.path(), &inventory(), seed, |_| unissued())
            .unwrap();
        request(&restarted, &key, unissued, 401, "invalid_model_key").await;
    }

    #[tokio::test]
    async fn mac_credential_first_start_outage_requires_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Arc::new(Clones::new());
        clones
            .restore(dir.path(), &inventory(), seed, |_| {
                CredentialDecision::Unavailable
            })
            .unwrap();
        let key = placeholder(SEED, "instance-7");
        request(
            &clones,
            &key,
            || CredentialDecision::Unavailable,
            503,
            "model_credentials_unavailable",
        )
        .await;
        request(
            &clones,
            &key,
            || CredentialDecision::Unknown,
            401,
            "invalid_model_key",
        )
        .await;
        request(&clones, &key, unissued, 503, "authenticated").await;
    }

    #[tokio::test]
    async fn mac_credential_mixed_inventory_only_accepts_unissued_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let host = inventory();
        host.vms.borrow_mut().insert("orbit-task-8".into());
        host.answer(
            "status",
            ok(r#"{"state":"running","vm":{"internetAddress":"192.168.64.8"}}"#),
        );
        let clones = Arc::new(Clones::new());
        clones
            .restore(dir.path(), &host, seed, |key| match key.instance_id() {
                Some(7) => CredentialDecision::Unknown, // Issued, but this is the wrong key.
                Some(8) => CredentialDecision::Unissued {
                    instance_id: 8,
                    guarded: false,
                },
                _ => panic!("unexpected clone"),
            })
            .unwrap();
        let key = placeholder(SEED, "instance-7");
        assert!(!clones.matches_candidate(7, &InstanceCredential::new(key.clone())));
        request(
            &clones,
            &key,
            || CredentialDecision::Unknown,
            401,
            "invalid_model_key",
        )
        .await;
        request(&clones, KEY, verified, 503, "authenticated").await;

        let legacy = placeholder(SEED, "instance-8");
        let ip = "192.168.64.8".parse().unwrap();
        request_from(
            &clones,
            ip,
            &legacy,
            || CredentialDecision::Unissued {
                instance_id: 8,
                guarded: false,
            },
            503,
            "authenticated",
        )
        .await;
        // A subsequent issuance supersedes even a previously confirmed placeholder.
        request_from(
            &clones,
            ip,
            &legacy,
            || CredentialDecision::Unknown,
            401,
            "invalid_model_key",
        )
        .await;
    }

    #[tokio::test]
    async fn mac_credential_sleep_and_wake_replace_the_address() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Arc::new(Clones::new());
        clones
            .restore(dir.path(), &inventory(), seed, |_| unissued())
            .unwrap();
        let params = json!({"instance_id":7,"address":IP});
        let key = placeholder(SEED, "instance-7");
        settle(
            &clones,
            action::INSTANCE_SLEEP,
            &params,
            Ok(json!({"stopped":true})),
        )
        .unwrap();
        request(&clones, &key, unissued, 403, "model_peer_unknown").await;
        let new_ip: IpAddr = "192.168.64.10".parse().unwrap();
        settle(
            &clones,
            action::INSTANCE_WAKE,
            &params,
            Ok(json!({"running":true,"address":new_ip})),
        )
        .unwrap();
        request(&clones, &key, unissued, 403, "model_peer_unknown").await;
        request_from(&clones, new_ip, &key, unissued, 503, "authenticated").await;
        clones.register(8, Some(IP));
        assert_eq!(
            clones.peer(IP, |_| None).await,
            PeerIdentity::Container(identity(8))
        );
        request(&clones, &key, unissued, 403, "model_key_mismatch").await;

        settle(
            &clones,
            action::INSTANCE_SLEEP_FROZEN,
            &params,
            Ok(json!({"stopped":true})),
        )
        .unwrap();
        assert_eq!(
            clones.peer(new_ip, |_| panic!("asleep")).await,
            PeerIdentity::Unknown
        );
        settle(
            &clones,
            action::INSTANCE_WAKE_TASK,
            &params,
            Ok(json!({"running":true,"address":null})),
        )
        .unwrap();
        assert_eq!(clones.peer(new_ip, |_| None).await, PeerIdentity::Unknown);
        assert_eq!(
            clones.peer(new_ip, move |_| Some(new_ip)).await,
            PeerIdentity::Container(identity(7))
        );
        request_from(&clones, new_ip, KEY, verified, 503, "authenticated").await;
        settle(&clones, action::INSTANCE_WAKE_TASK, &params, failed()).unwrap_err();
        assert_eq!(clones.peer(new_ip, |_| None).await, PeerIdentity::Unknown);
    }

    fn created() -> Result<Value, ActionError> {
        Ok(json!({"platform": "macos", "container": "orbit-task-7"}))
    }

    fn failed() -> Result<Value, ActionError> {
        Err(ActionError::coded("validation.failed", "no"))
    }

    #[test]
    fn only_clones_on_the_shared_network_are_served() {
        let ip = |text: &str| text.parse::<IpAddr>().expect("address");
        assert!(clone_peer(ip("192.168.64.9")));
        assert!(clone_peer(ip("192.168.64.254")));
        assert!(!clone_peer(ip("192.168.64.1")));
        assert!(!clone_peer(ip("192.168.65.9")));
        assert!(!clone_peer(ip("127.0.0.1")));
        assert!(!clone_peer(ip("10.44.0.2")));
        assert!(!clone_peer(ip("::ffff:192.168.64.9")));
    }

    #[test]
    fn the_hubs_instance_identity_is_what_is_admitted() {
        let clones = Clones::new();
        clones.register(7, None);
        assert!(clones.admits("instance-7"));
        for other in [
            "instance-8",
            "orbit-task-7",
            "instance-07",
            "instance-+7",
            "instance-",
            "7",
        ] {
            assert!(!clones.admits(other), "{other}");
        }
        clones.revoke(7);
        assert!(!clones.admits("instance-7"));
    }

    #[tokio::test]
    async fn mac_credential_new_clone_never_gets_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let clones = Clones::new();
        clones
            .restore(dir.path(), &FakeHost::default(), seed, |_| unissued())
            .unwrap();
        let env = admit_in(&clones, 7, None, issued).unwrap();
        assert!(clones.admits("instance-7"));
        let token = KEY;
        let key = placeholder(SEED, "instance-7");
        assert!(!env.contains(&key));
        let restarted = Arc::new(Clones::new());
        restarted
            .restore(dir.path(), &inventory(), seed, |_| unissued())
            .unwrap();
        request(&restarted, &key, unissued, 401, "invalid_model_key").await;
        assert!(env.contains("ANTHROPIC_BASE_URL=http://192.168.64.1:8319\n"));
        assert!(env.contains(&format!("ANTHROPIC_AUTH_TOKEN={token}\n")));
        assert!(env.contains(&format!("ROUTER_TOKEN={token}\n")));
        assert!(env.contains("GROK_MODELS_BASE_URL=http://192.168.64.1:8319/v1\n"));
    }

    #[test]
    fn guest_orbit_facts_model_env_names_the_orbit_services_door() {
        let env = admit_in(&Clones::new(), 7, None, issued).unwrap();
        assert!(env.ends_with("ORBIT_SERVICES_URL=http://192.168.64.1:8319\n"));
        assert_eq!(env.matches("ORBIT_SERVICES_URL=").count(), 1);
        // The Linux container environment is unchanged.
        assert!(!container_environment(BRIDGE, "t").contains("ORBIT_SERVICES_URL"));
    }

    #[test]
    fn a_failed_fetch_admits_nothing_and_names_no_key() {
        let clones = Clones::new();
        let error = admit_in(&clones, 7, None, |_| CredentialDecision::Unavailable).unwrap_err();
        assert!(!error.contains(SEED));
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn codex_points_its_orbit_provider_at_the_bridge_without_a_secret() {
        let config = codex_config();
        assert!(config.contains("model_provider = \"orbit\"\n"));
        assert!(config.contains("base_url = \"http://192.168.64.1:8319/v1\"\n"));
        assert!(config.contains("$ROUTER_TOKEN"));
    }

    #[test]
    fn a_created_clone_answers_only_the_base_url() {
        let clones = Clones::new();
        admit_in(&clones, 7, None, issued).unwrap();
        let params = json!({"instance_id": 7});
        let output = settle(&clones, action::INSTANCE_CREATE, &params, created()).unwrap();
        assert!(clones.admits("instance-7"));
        assert_eq!(
            output["ai_router"],
            json!({"base_url": "http://192.168.64.1:8319"})
        );
        let token = KEY;
        let output = output.to_string();
        assert!(!output.contains(token));
        assert!(!output.contains(SEED));
        assert!(!output.contains("ANTHROPIC"));
    }

    #[test]
    fn a_failed_create_revokes_the_admission_it_made() {
        let clones = Clones::new();
        admit_in(&clones, 7, None, issued).unwrap();
        let params = json!({"instance_id": 7});
        let error = settle(&clones, action::INSTANCE_CREATE, &params, failed()).unwrap_err();
        assert_eq!(error.code(), "validation.failed");
        assert!(!clones.admits("instance-7"));
    }

    #[test]
    fn destroy_revokes_even_when_the_clone_could_not_be_deleted() {
        let clones = Clones::new();
        clones.register(7, None);
        clones.register(8, None);
        let params = json!({"instance_id": 7});
        let destroy = |outcome| settle(&clones, action::INSTANCE_DESTROY, &params, outcome);
        destroy(failed()).unwrap_err();
        assert!(!clones.admits("instance-7"));
        assert!(clones.admits("instance-8"));
        let output = destroy(created()).unwrap();
        assert!(output.get("ai_router").is_none());
    }

    #[test]
    fn orders_without_an_instance_id_or_of_another_kind_change_nothing() {
        let clones = Clones::new();
        clones.register(7, None);
        settle(&clones, action::INSTANCE_DESTROY, &json!({}), created()).unwrap();
        settle(&clones, action::PING, &json!({"instance_id": 7}), created()).unwrap();
        assert!(clones.admits("instance-7"));
    }

    #[test]
    fn a_wake_or_a_registration_moves_the_counter_the_listener_waits_on() {
        let clones = Clones::new();
        let mut woken = clones.wakes();
        clones.wake();
        assert!(woken.has_changed().unwrap());
        assert!(!clones.admits("instance-7"));
        woken.mark_unchanged();
        clones.register(7, None);
        assert!(woken.has_changed().unwrap());
        woken.mark_unchanged();
        clones.revoke(7);
        assert!(!woken.has_changed().unwrap());
    }
}
