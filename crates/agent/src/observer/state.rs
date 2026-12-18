//! The node state digest ([`NodeState`]), put into the node state bucket (`$KV.<prefix>_node_state.<node>`): each installed role's
//! plan digests and drift, the installed apt packages, release Tools and agent version, and a
//! digest of the agent settings.
//!
//! The observer rechecks drift briefly and reads again when an action finished, when dpkg's status or the role
//! marks changed (checked every heartbeat), and on the last heartbeat before [`STATE_INTERVAL_SECS`]
//! pass since its last publish. It publishes when the state changed or on that last heartbeat, the
//! rule of `FactSender` in `apps/agent/src/facts.rs` (hardimpactdev/orbit `main`). So a publish
//! follows the one before it within the interval and one read, even when an action woke a read in
//! between that sent nothing, well within the bucket's 75 s max age.
//!
//! Role and settings digests are keyed with a random key made at agent start that never leaves
//! the process. They compare equal only within one message stream, which is all the Gateway
//! needs, and reveal nothing about what they cover (the Instance proxy may carry a login).

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use orbit_proto::{
    HEARTBEAT_INTERVAL_SECS,
    state::{
        DnsObservation, KernelObservation, NodeState, RoleState, STATE_INTERVAL_SECS,
        TimeObservation,
    },
};
use sha2::{Digest, Sha256};

use orbit_proto::station::{StationInstall, StationObservation};

use crate::executor::roles::runtime::ActiveStation;
use crate::executor::roles::{self, Settings, check};
use crate::executor::{
    firewall,
    node_setup::{Files, fleet_root_ca},
    role,
};
use orbit_agent_tools::agent_install::runtime;

const STATE_INTERVAL: Duration = Duration::from_secs(STATE_INTERVAL_SECS);
const HEARTBEAT: Duration = Duration::from_secs(HEARTBEAT_INTERVAL_SECS);
const REBOOT_MARKER: &str = "/var/run/reboot-required";
/// How long after a read whose state was published the same state is published again: the last heartbeat tick before
/// [`STATE_INTERVAL`] passes.
const KEEPALIVE: Duration = STATE_INTERVAL.saturating_sub(HEARTBEAT);

/// The per-process key for reported digests.
#[derive(Clone)]
pub struct SessionKey([u8; 32]);

impl SessionKey {
    /// 32 random bytes.
    pub fn new() -> std::io::Result<Self> {
        use std::io::Read;
        let mut key = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        Ok(Self(key))
    }

    /// The keyed digest of `value`: 32 hex characters of HMAC-SHA256.
    pub fn mark(&self, value: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(value.as_bytes());
        check::hex(&mac.finalize().into_bytes()[..16])
    }
}

/// Reads local role facts and checks the host firewall against its persisted mode.
pub fn observe(s: &Settings, node: &str, key: &SessionKey) -> NodeState {
    let observed_at = chrono::Utc::now();
    let effective = s.effective();
    let s = &effective;
    let packages = super::packages::installed();
    let plans: Vec<(String, Vec<roles::Step>)> = role::installed_roles(&s.role_marks())
        .into_iter()
        .map(|r| {
            let steps = roles::install(&r, s);
            (r, steps)
        })
        .collect();
    let facts = check::Facts::read(
        packages.keys().cloned().collect(),
        &plans.iter().map(|(_, p)| p.as_slice()).collect::<Vec<_>>(),
    );
    let roles = plans
        .iter()
        .map(|(r, steps)| {
            let state = RoleState {
                planned: key.mark(&check::plan_digest(steps)),
                applied: role::applied(s, r).map(|d| key.mark(&d)),
                drift: check::drift(steps, &facts),
            };
            (r.clone(), state)
        })
        .collect();
    let (station, station_observation) =
        observe_station_at(Path::new(&roles::runtime::root(s)), s.station.as_ref());
    NodeState {
        apt_auto_upgrades_disabled: Some(crate::host_maintenance::apt_auto_upgrades_disabled()),
        fleet_root_ca_sha256: Some(fleet_root_ca::observed_sha256(&Files::system(), &s.prefix)),
        reboot_required: crate::host_maintenance::reboot_required(
            std::env::consts::OS,
            Path::new(REBOOT_MARKER),
        ),
        kernel: super::kernel::observe(),
        time: Some(super::time::observe()),
        dns: Some(super::dns::observe(Some(s.wireguard_interface()))),
        node: node.into(),
        observed_at,
        roles,
        tools: tools(s, packages),
        tool_names: BTreeMap::new(),
        tool_updates: BTreeMap::new(),
        tool_updates_checked_at: None,
        settings: key.mark(&format!("{s:?}")),
        reserved: crate::executor::tools::reserved(s)
            .into_iter()
            .map(|(package, code)| (package, code.to_owned()))
            .collect(),
        role_settings: Some(s.role_settings_digest()),
        pki: s.pki.as_ref().map(orbit_proto::pki::NodePki::digest),
        runtimes: Some(s.runtimes().digest()),
        station,
        station_observation: Some(station_observation),
        bridge_address: bridge_address(s),
        firewall: firewall::observe(s),
        wireguard_peer: orbit_agent_vpn::observe(s.wireguard_interface(), &s.prefix),
        apt_repositories: super::packages::apt_repositories(&s.prefix),
        instance_power: match instance_power(s) {
            Ok(power) => power,
            Err(error) => {
                tracing::warn!(%error, "read development Instance power");
                BTreeMap::new()
            }
        },
    }
}

/// Truthfully reports the active Station identity digest only when `<state>/station.json` holds
/// a valid identity AND `<runtime_root>/conn-server/current` resolves to that identity's archive digest
/// folder on disk with all required Station files present.
#[cfg(test)]
fn observed_station_at(
    runtime_root: &Path,
    station: Option<&orbit_proto::station::StationIdentity>,
) -> Option<String> {
    observe_station_at(runtime_root, station).0
}

/// The host Station as [`NodeState::station`] and [`NodeState::station_observation`] report it: the verified
/// identity's digest only when it is the complete active install, and the install state with the release ID
/// `current` actually names. The observation's `instances` are left for [`with_instance_stations`].
fn observe_station_at(
    runtime_root: &Path,
    station: Option<&orbit_proto::station::StationIdentity>,
) -> (Option<String>, StationObservation) {
    let verified = station.filter(|identity| identity.validate().is_ok());
    let (install, active) = match roles::runtime::inspect_active_station(runtime_root) {
        ActiveStation::Missing => (StationInstall::Missing, None),
        ActiveStation::Corrupt => (StationInstall::Corrupt, None),
        ActiveStation::Unavailable => (StationInstall::Unavailable, None),
        ActiveStation::Active { id, .. } => {
            let install = if verified.is_some_and(|identity| identity.sha256 == id) {
                StationInstall::Current
            } else {
                StationInstall::Mismatched
            };
            (install, Some(id))
        }
    };
    let digest = verified
        .filter(|_| install == StationInstall::Current)
        .map(orbit_proto::station::StationIdentity::digest);
    (
        digest,
        StationObservation {
            install,
            active,
            instances: BTreeMap::new(),
        },
    )
}

/// Adds the reconciliation outcome of each running Instance's Conn Server, which only the running Technician knows,
/// to `state`'s Station observation. Only outcomes from a container run that is still current are reported.
pub(crate) fn with_instance_stations(
    state: NodeState,
    stations: &orbit_agent::conn_guest::DeferredStationSet,
) -> NodeState {
    with_instance_stations_using(state, stations, crate::executor::instance::running_since)
}

pub(crate) fn with_instance_stations_using(
    mut state: NodeState,
    stations: &orbit_agent::conn_guest::DeferredStationSet,
    running_since: impl FnMut(&str, &str) -> Result<Option<String>, String>,
) -> NodeState {
    if let Some(observation) = state.station_observation.as_mut() {
        observation.instances = stations.observations(running_since);
    }
    state
}

fn instance_power(s: &Settings) -> Result<BTreeMap<u64, orbit_proto::PowerState>, String> {
    use orbit_proto::PowerState::{Asleep, Awake};
    orbit_caddy::block_on(async {
        let held = crate::executor::roles::caddy::node(s).hold().await?;
        let state = held.state();
        Ok(state
            .sites
            .values()
            .filter_map(|site| site.instance())
            .map(|id| (id, Awake))
            .chain(state.sleeping.keys().map(|&id| (id, Asleep)))
            .collect())
    })?
}

/// The Instance bridge's address, when the node has the bridge. A failed read reports none and is logged; the next
/// report reads it again.
fn bridge_address(s: &Settings) -> Option<String> {
    match roles::access::bridge_gateway(s) {
        Ok(address) => address.map(|a| a.to_string()),
        Err(error) => {
            tracing::warn!(%error, "read the Instance bridge address");
            None
        }
    }
}

/// Installed packages per Tool Manager: dpkg's `apt` packages, the `release` Tools in place, and
/// the `agent` Tool (`orbit-agent`) at the version of the agent folder it runs from.
fn tools(
    s: &Settings,
    apt: BTreeMap<String, String>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    let release = super::packages::release_versions(&Path::new(&s.opt()).join("tools"));
    let root = PathBuf::from(s.agent_folder());
    let agent = runtime::version_of(&root, Path::new(&s.agent.path))
        .map(|v| ("orbit-agent".to_owned(), v))
        .into_iter()
        .collect();
    BTreeMap::from([
        ("apt".to_owned(), apt),
        ("release".to_owned(), release),
        ("agent".to_owned(), agent),
    ])
}

/// Decides when to read and publish: a state whose content changed, or any state when [`KEEPALIVE`] passed since the
/// read of the last one published. Only a publish moves that time: a read that sends nothing, or a publish that fails,
/// never puts the next one off.
#[derive(Default)]
struct Sender {
    /// The content of the last state published and when its read started.
    last: Option<(String, Instant)>,
}

impl Sender {
    /// Whether a read at `now` is due without a change or a wake: nothing was published yet, or [`KEEPALIVE`] passed.
    fn stale(&self, now: Instant) -> bool {
        self.last
            .as_ref()
            .is_none_or(|(_, at)| now.duration_since(*at) >= KEEPALIVE)
    }

    /// Whether `state`, read at `read_at`, is published.
    fn due(&self, state: &NodeState, read_at: Instant) -> bool {
        match &self.last {
            Some((digest, _)) => *digest != content(state) || self.stale(read_at),
            None => true,
        }
    }

    fn sent(&mut self, state: &NodeState, read_at: Instant) {
        self.last = Some((content(state), read_at));
    }
}

/// A digest of the state that can trigger publication. Metrics are sampled when a publish is due.
fn content(state: &NodeState) -> String {
    let body = serde_json::to_vec(&(
        state.reboot_required,
        state.kernel.as_ref().map(KernelObservation::facts),
        state.time.as_ref().map(TimeObservation::facts),
        state.dns.as_ref().map(DnsObservation::facts),
        &state.roles,
        &state.tools,
        &state.settings,
        &state.reserved,
        &state.apt_repositories,
        &state.role_settings,
        &state.runtimes,
        &state.station,
        &state.station_observation,
        &state.firewall,
        &state.wireguard_peer,
        &state.instance_power,
    ))
    .expect("state serializes");
    check::hex(&Sha256::digest(body))
}

/// What changes when dpkg installs or removes a package, a role mark changes, or a file, folder
/// or link an installed role writes is edited, moved or gets another owner or mode: the status
/// change time (`ctime`) of each, read without opening the file.
fn stamp(s: &Settings) -> Vec<(String, Option<(i64, i64)>)> {
    let effective = s.effective();
    let s = &effective;
    let changed = |p: &str| {
        std::fs::symlink_metadata(p)
            .ok()
            .map(|m| (m.ctime(), m.ctime_nsec()))
    };
    let mut paths = vec![
        super::packages::DPKG_STATUS.to_string(),
        REBOOT_MARKER.to_owned(),
        s.role_settings_path(),
        s.runtimes_path(),
        s.station_path(),
        format!(
            "{}/{}/current",
            roles::runtime::root(s),
            roles::runtime::station::DIR_NAME
        ),
        "/etc/chrony/chrony.conf".to_owned(),
        "/etc/chrony/conf.d".to_owned(),
        "/etc/chrony/sources.d".to_owned(),
        "/etc/resolv.conf".to_owned(),
        "/etc/apt/sources.list.d".to_owned(),
        "/etc/apt/keyrings".to_owned(),
    ];
    for r in role::installed_roles(&s.role_marks()) {
        paths.push(format!("{}/{r}", s.role_marks()));
        paths.extend(check::watched_paths(&roles::install(&r, s)));
    }
    paths
        .into_iter()
        .map(|p| {
            let c = changed(&p);
            (p, c)
        })
        .collect()
}

const DRIFT_RECHECK: &[Duration] = &[
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

type DriftSig = Vec<(String, Vec<String>)>;

// The map already orders roles by name. A plan mismatch alone needs a converge.
fn drift_signature(roles: &BTreeMap<String, RoleState>) -> DriftSig {
    roles
        .iter()
        .filter(|(_, role)| !role.drift.is_empty())
        .map(|(name, role)| (name.clone(), role.drift.clone()))
        .collect()
}

// Local systemd units and containers can start without changing watched ctimes
// or sending a NATS event. Only recheck drift, remembering exhausted signatures
// so neither healthy nodes nor persistent failures need extra steady-state reads.
#[derive(Default)]
struct DriftBackoff {
    active: Option<(DriftSig, usize)>,
}

impl DriftBackoff {
    fn record(&mut self, sig: DriftSig, now: Instant, reset: bool) -> Option<Instant> {
        if sig.is_empty() {
            self.active = None;
            return None;
        }
        let step = match &mut self.active {
            Some((previous, step)) if !reset && *previous == sig => {
                *step = (*step + 1).min(DRIFT_RECHECK.len());
                *step
            }
            _ => {
                self.active = Some((sig, 0));
                0
            }
        };
        DRIFT_RECHECK.get(step).map(|&delay| now + delay)
    }
}

/// Puts the node's state on its key subject `subject` on change and every [`STATE_INTERVAL`]. `changed`
/// wakes it after an action. `stations` holds the Station reconciliation outcome of each running Instance.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    js: async_nats::jetstream::Context,
    subject: String,
    settings: Settings,
    node: String,
    key: SessionKey,
    changed: Arc<tokio::sync::Notify>,
    running: crate::executor::bus::Running,
    stations: Arc<orbit_agent::conn_guest::DeferredStationSet>,
) {
    let settings = Arc::new(settings);
    let mut sender = Sender::default();
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    let mut last_stamp = None;
    let mut drift_backoff = DriftBackoff::default();
    let mut drift_next: Option<Instant> = None;
    loop {
        let (by_action, by_recheck) = tokio::select! {
            _ = tick.tick() => (false, false),
            () = changed.notified() => (true, false),
            () = async {
                match drift_next {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => (false, true),
        };
        if by_recheck {
            drift_next = None;
        }
        let woken = by_action || by_recheck;
        let read_at = Instant::now();
        let s = settings.clone();
        let now_stamp = match tokio::task::spawn_blocking(move || stamp(&s)).await {
            Ok(stamp) => stamp,
            Err(err) => {
                tracing::warn!(%err, "read node state stamp");
                continue;
            }
        };
        if !woken && !sender.stale(read_at) && last_stamp.as_ref() == Some(&now_stamp) {
            continue;
        }
        let (s, n, k) = (settings.clone(), node.clone(), key.clone());
        let st = stations.clone();
        let state = match tokio::task::spawn_blocking(move || {
            with_instance_stations(observe(&s, &n, &k), &st)
        })
        .await
        {
            Ok(state) => state,
            Err(err) => {
                tracing::warn!(%err, "read node state");
                drift_next = None;
                continue;
            }
        };
        // While the agent's restart is next, the reconcile is left for the restarted agent.
        if state.firewall.is_none_or(|state| state.needs_reconcile())
            && let Some(_hold) = running.hold()
        {
            let settings = settings.clone();
            match tokio::task::spawn_blocking(move || firewall::reconcile(&settings, None)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "firewall reconciliation failed"),
                Err(error) => tracing::warn!(%error, "firewall reconciliation task failed"),
            }
        }
        last_stamp = Some(now_stamp);
        drift_next = drift_backoff.record(drift_signature(&state.roles), Instant::now(), by_action);
        if !sender.due(&state, read_at) {
            continue;
        }
        let payload = match serde_json::to_vec(&state) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(%err, "encode node state");
                continue;
            }
        };
        match orbit_proto::kv::put(&js, subject.clone(), payload).await {
            Ok(()) => sender.sent(&state, read_at),
            Err(err) => tracing::warn!(%err, "state put failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn drift_rechecks_stop_even_across_keepalives() {
        let mut backoff = DriftBackoff::default();
        let sig = || vec![("app-dev".into(), vec!["proxy".into()])];
        let mut now = Instant::now();
        for ms in [250, 500, 1000, 2000, 4000, 8000] {
            let next = now + Duration::from_millis(ms);
            assert_eq!(backoff.record(sig(), now, false), Some(next));
            now = next;
        }
        for n in 0..=2 {
            assert_eq!(backoff.record(sig(), now + KEEPALIVE * n, false), None);
        }
    }

    #[test]
    fn drift_rechecks_restart_on_changes_actions_and_recurrence() {
        let mut backoff = DriftBackoff::default();
        let now = Instant::now();
        let first = Some(now + Duration::from_millis(250));
        let sig = |step: &str| vec![("app-dev".into(), vec![step.into()])];
        assert_eq!(backoff.record(sig("proxy"), now, false), first);
        assert_eq!(backoff.record(sig("caddy"), now, false), first);
        assert_eq!(backoff.record(sig("caddy"), now, true), first);
        assert_eq!(backoff.record(vec![], now, false), None);
        assert_eq!(backoff.record(sig("caddy"), now, false), first);
    }

    #[test]
    fn plan_mismatches_alone_do_not_trigger_drift_rechecks() {
        let mut roles = BTreeMap::from([(
            "app-dev".into(),
            RoleState {
                planned: "new".into(),
                applied: Some("old".into()),
                drift: vec![],
            },
        )]);
        assert!(drift_signature(&roles).is_empty());
        roles.get_mut("app-dev").unwrap().drift.push("proxy".into());
        assert_eq!(
            drift_signature(&roles),
            vec![("app-dev".into(), vec!["proxy".into()])]
        );
    }

    fn settings(name: &str) -> Settings {
        let mut s = roles::tests::settings("orbit");
        s.state = std::env::temp_dir()
            .join(format!("orbit-state-{name}-{}", std::process::id()))
            .to_str()
            .unwrap()
            .into();
        let _ = fs::remove_dir_all(&s.state);
        fs::create_dir_all(s.role_marks()).unwrap();
        s
    }

    #[test]
    fn a_role_is_in_sync_only_after_its_current_steps_were_applied() {
        let s = settings("sync");
        let key = SessionKey::new().unwrap();
        // gateway installs nothing, so applying it touches nothing on the host.
        role::apply(
            &s,
            "gateway",
            &roles::install("gateway", &s),
            &mut roles::Run::default(),
        )
        .unwrap();
        // A mark without a digest: installed before digests were recorded, or its apply failed.
        fs::write(format!("{}/websocket", s.role_marks()), b"").unwrap();

        let state = observe(&s, "n1", &key);
        assert_eq!(state.node, "n1");
        assert!(state.roles["gateway"].in_sync());
        assert!(!state.roles["websocket"].in_sync());
        assert_eq!(state.roles["websocket"].applied, None);
        assert!(state.tools.contains_key("apt"));
        // The packages no Tool writes go to the Gateway with their refusal codes.
        assert_eq!(state.reserved["caddy"], "tool.package_role_owned");
        assert_eq!(state.reserved["openssh-server"], "tool.package_protected");

        // A digest recorded for other steps (older code or settings) is not in sync.
        fs::write(format!("{}/gateway", s.role_marks()), b"0000").unwrap();
        assert!(!observe(&s, "n1", &key).roles["gateway"].in_sync());
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn reported_digests_are_keyed_and_leak_no_setting() {
        let mut s = settings("keyed");
        s.instance_proxy = Some("http://user:sekret-proxy-login@proxy:3128".into());
        role::apply(&s, "gateway", &[], &mut roles::Run::default()).unwrap();
        let (a, b) = (SessionKey::new().unwrap(), SessionKey::new().unwrap());
        let (sa, sb) = (observe(&s, "n1", &a), observe(&s, "n1", &b));
        let body = serde_json::to_string(&sa).unwrap();
        assert!(!body.contains("sekret"), "{body}");
        assert!(!body.contains(&check::plan_digest(&[])));
        // Another key gives other digests for the same node.
        assert_ne!(sa.settings, sb.settings);
        assert_ne!(sa.roles["gateway"].planned, sb.roles["gateway"].planned);
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn the_stamp_changes_when_a_role_file_changes() {
        let s = settings("stamp");
        role::apply(&s, "gateway", &[], &mut roles::Run::default()).unwrap();
        let before = stamp(&s);
        assert_eq!(before, stamp(&s));
        // The stamp covers the role marks (and through them, each role's files).
        std::thread::sleep(Duration::from_millis(10));
        fs::write(format!("{}/gateway", s.role_marks()), b"edited").unwrap();
        assert_ne!(before, stamp(&s));
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn kernel_and_reboot_changes_publish_without_timestamp_churn() {
        let mut sender = Sender::default();
        let now = Instant::now();
        let mut state: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1", "observed_at": "2026-12-14T01:00:00Z",
            "roles": {}, "tools": {}, "settings": "",
            "kernel": {"running_release": "6.8.0-85-generic", "security_update_available": false}
        }))
        .unwrap();
        sender.sent(&state, now);
        let kernel = state.kernel.as_mut().unwrap();
        kernel.observed_at = Some("2026-12-14T01:00:05Z".into());
        kernel.security_checked_at = kernel.observed_at.clone();
        assert!(!sender.due(&state, now));

        state.reboot_required = true;
        assert!(sender.due(&state, now));
        sender.sent(&state, now);
        state.kernel.as_mut().unwrap().security_update_available = None;
        assert!(sender.due(&state, now));
        sender.sent(&state, now);
        let kernel = state.kernel.take();
        assert!(sender.due(&state, now));
        sender.sent(&state, now);
        state.kernel = kernel;
        assert!(sender.due(&state, now));
    }

    #[test]
    fn state_is_sent_on_change_and_again_after_the_interval() {
        let mut sender = Sender::default();
        let start = Instant::now();
        let s = settings("sender");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        assert!(sender.due(&state, start));
        sender.sent(&state, start);

        let mut later = state.clone();
        later.observed_at += chrono::TimeDelta::seconds(10);
        assert!(!sender.due(&later, start + Duration::from_secs(10)));

        let mut changed = later.clone();
        changed
            .tools
            .get_mut("apt")
            .unwrap()
            .insert("new-package".into(), "1".into());
        assert!(sender.due(&changed, start + Duration::from_secs(10)));
        assert!(sender.due(&later, start + STATE_INTERVAL));
        fs::remove_dir_all(&s.state).unwrap();
    }

    /// The Gateway waits [`STATE_INTERVAL`] and a little more for a report. A read an action woke that sends nothing
    /// must not put the next publish off, so on heartbeat ticks the same state goes out again within the interval.
    #[test]
    fn a_woken_read_that_sends_nothing_does_not_put_off_the_next_publish() {
        let mut sender = Sender::default();
        let s = settings("keepalive");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        // Reads start just after each heartbeat tick.
        let start = Instant::now();
        let tick =
            |n: u64| start + HEARTBEAT * u32::try_from(n).unwrap() + Duration::from_millis(5);
        sender.sent(&state, tick(0));

        // An order wakes a read before the keepalive; the state is the same, so nothing is sent.
        let woken = start + KEEPALIVE - Duration::from_secs(1);
        assert!(!sender.due(&state, woken));
        // A read woken after it sends the same state again.
        assert!(sender.due(&state, start + STATE_INTERVAL - Duration::from_secs(1)));

        // The first tick on which the publish is due comes before the interval passed.
        let next = (1..)
            .map(tick)
            .find(|at| sender.stale(*at) && sender.due(&state, *at))
            .unwrap();
        assert!(
            next.duration_since(tick(0)) <= STATE_INTERVAL,
            "{:?}",
            next.duration_since(tick(0))
        );
        assert!(!sender.stale(tick(0) + KEEPALIVE - Duration::from_millis(1)));
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn observed_station_reports_digest_only_when_disk_matches_persisted_identity() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let digest = "b".repeat(64);
        let identity = orbit_proto::station::StationIdentity {
            commit: "a".repeat(40),
            sha256: digest.clone(),
            bytes: 2048,
        };

        let install = |station: Option<&orbit_proto::station::StationIdentity>| {
            let observation = observe_station_at(&root, station).1;
            (observation.install, observation.active)
        };

        // Nothing installed on disk -> None even if station.json has an identity.
        assert_eq!(observed_station_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (StationInstall::Missing, None));
        assert_eq!(install(None), (StationInstall::Missing, None));

        // Install complete Station tree under `<root>/conn-server/<sha256>`.
        let dir = root.join("conn-server").join(&digest);
        for (rel, exec) in [
            ("conn-server", true),
            ("chrome.json", false),
            ("sdk-host/index.mjs", false),
            ("sdk-host/drivers/claude.mjs", false),
            (
                "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                false,
            ),
        ] {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"ok").unwrap();
            if exec {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        // Still None until `current` symlink points to the digest folder.
        assert_eq!(observed_station_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (StationInstall::Missing, None));

        // A `current` that is not a link, or links outside the release folders, is corrupt, not missing.
        let current = root.join("conn-server/current");
        fs::create_dir(&current).unwrap();
        assert_eq!(install(Some(&identity)), (StationInstall::Corrupt, None));
        fs::remove_dir(&current).unwrap();
        symlink(format!("../{digest}"), &current).unwrap();
        assert_eq!(install(Some(&identity)), (StationInstall::Corrupt, None));
        fs::remove_file(&current).unwrap();

        symlink(&digest, &current).unwrap();
        assert_eq!(
            observed_station_at(&root, Some(&identity)),
            Some(identity.digest())
        );
        assert_eq!(
            install(Some(&identity)),
            (StationInstall::Current, Some(digest.clone()))
        );

        // If `station.json` names a different archive than `current`, report None (drift!), and the release that
        // is actually active.
        let other = orbit_proto::station::StationIdentity {
            sha256: "c".repeat(64),
            ..identity.clone()
        };
        assert_eq!(observed_station_at(&root, Some(&other)), None);
        assert_eq!(
            install(Some(&other)),
            (StationInstall::Mismatched, Some(digest.clone()))
        );
        // No (or an invalid) persisted identity: the active release is not a verified one.
        assert_eq!(
            install(None),
            (StationInstall::Mismatched, Some(digest.clone()))
        );
        let invalid = orbit_proto::station::StationIdentity {
            bytes: 0,
            ..identity.clone()
        };
        assert_eq!(observed_station_at(&root, Some(&invalid)), None);
        assert_eq!(
            install(Some(&invalid)),
            (StationInstall::Mismatched, Some(digest.clone()))
        );

        // If a required file is removed from disk, report None (truthful drift!): the install is corrupt.
        fs::remove_file(dir.join("sdk-host/index.mjs")).unwrap();
        assert_eq!(observed_station_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (StationInstall::Corrupt, None));
    }

    #[test]
    fn instance_station_outcomes_join_the_observed_station_only_for_their_container_run() {
        use orbit_proto::station::{InstanceStation, InstanceStationState};

        let stations = orbit_agent::conn_guest::DeferredStationSet::default();
        let outcome = |state| {
            Some(InstanceStation {
                state,
                target: Some("0.7.7".into()),
            })
        };
        let run = |r: &str| Some(r.to_owned());
        // 1: deferred in the run still current. 2: failed, then the container stopped (or hibernated).
        // 3: failed, then the container restarted. 4: recorded when its run could not be read.
        // 5: deferred, but the container cannot be read now.
        stations.observe(
            "p",
            "instance-1",
            outcome(InstanceStationState::DeferredBusy),
            run("a"),
        );
        stations.observe(
            "p",
            "instance-2",
            outcome(InstanceStationState::Failed),
            run("a"),
        );
        stations.observe(
            "p",
            "instance-3",
            outcome(InstanceStationState::Failed),
            run("a"),
        );
        stations.observe(
            "p",
            "instance-4",
            outcome(InstanceStationState::DeferredProbeFailed),
            None,
        );
        stations.observe(
            "p",
            "instance-5",
            outcome(InstanceStationState::DeferredBusy),
            run("a"),
        );
        let containers = |_: &str, name: &str| match name {
            "instance-1" | "instance-4" => Ok(run("a")),
            "instance-2" => Ok(None),
            "instance-3" => Ok(run("b")),
            _ => Err("incus unreachable".to_owned()),
        };

        let s = settings("stations");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        // `observe` reads the host install only; the running Technician adds each Instance's outcome.
        assert!(
            state
                .station_observation
                .as_ref()
                .unwrap()
                .instances
                .is_empty()
        );
        let before = content(&state);
        let state = with_instance_stations_using(state, &stations, containers);
        let instances = &state.station_observation.as_ref().unwrap().instances;
        let states: Vec<_> = instances.iter().map(|(id, o)| (*id, o.state)).collect();
        assert_eq!(
            states,
            [
                (1, InstanceStationState::DeferredBusy),
                (4, InstanceStationState::DeferredProbeFailed),
                // An unreadable container keeps its outcome: a failed read never hides a deferred Conn Server.
                (5, InstanceStationState::DeferredBusy),
            ]
        );
        // A changed outcome is a changed state, so the observer publishes it.
        assert_ne!(content(&state), before);

        // The stale outcomes are gone for good, even once the container answers the old run again.
        let again = stations.observations(|_, _| Ok(run("a")));
        assert_eq!(again.keys().copied().collect::<Vec<_>>(), [1, 4, 5]);
        fs::remove_dir_all(&s.state).unwrap();
    }
}
