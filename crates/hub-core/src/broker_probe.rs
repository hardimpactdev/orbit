//! The installed NATS broker probe: a strictly read-only look at the broker the Hub would adopt (`3D-5`) or relocate
//! (`3J-4`), before anything changes. `orbit-hub broker-probe` runs it.
//!
//! The probe passes only when all five checks pass:
//!
//! 1. **owner**: the effective broker owner ([`EffectiveBroker`]) is the one expected, and exactly one node holds the
//!    `nats` role, the one named; or, for an explicit legacy co-located adoption, the Hub owns the broker, no node
//!    holds `nats`, and the single `hub` node runs it.
//! 2. **service**: the Orbit Agent on that node reports `nats-server.service` active, running the pinned `nats-server`
//!    (by SHA-256) from its unit's `ExecStart=`, with `-c /etc/nats/nats.conf` ([`rpc::BrokerInspect`], the `nats`
//!    role's own host read).
//! 3. **endpoint**: the Hub's URL and the agents' URL each admit the Hub's nkey within a bounded time, answer from
//!    the same server, and a `tls://` URL is served over TLS.
//! 4. **config**: the broker listens where agents and the realtime URL expect it, nobody else holds those ports, and
//!    its authorization names the fleet's issuer and exactly the Hub users its rotation phase admits (public
//!    fingerprints of [`Keys::authorization`]), with a WebSocket TLS certificate exactly when `ORBIT_REALTIME_URL` is set.
//! 5. **jetstream**: the config keeps JetStream at [`nats::STORE_DIR`] owned by `nats`, and the account's orders and
//!    receipts streams exist on file storage.
//!
//! Read-only by construction: the database opens with `SQLITE_OPEN_READ_ONLY` and runs `SELECT`s only; the NATS client
//! is the probe's own, bounded in time and reconnects, and sends only the sealed `nats.inspect` call and JetStream
//! `INFO` requests. The probe never builds a [`crate::bus::Bus`], so it makes no stream or consumer, and never renders
//! or installs a broker config. Its report holds public keys, addresses and SHA-256 digests only, and every detail
//! passes [`orbit_redact::redact_credentials`] and the seed values before it prints.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use orbit_proto::rpc::{self, BrokerInspect, BrokerInspection};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE, nats};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::EffectiveBroker;
use crate::db::broker::BrokerOwner;
use crate::nats_auth::Keys;

/// The longest the probe waits to connect to one URL.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest one NATS request (the Orbit Agent call, a JetStream `INFO`) waits.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest the whole probe runs.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// The broker's unit and config file, as the `nats` role names them.
const UNIT: &str = "nats-server.service";
const CONFIG: &str = "/etc/nats/nats.conf";
const STORE_OWNER: &str = "nats";

/// Which broker the caller expects to find.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The broker of the node that holds the `nats` role.
    Node {
        node: String,
        /// The owner the Hub's broker settings must name.
        owner: BrokerOwner,
    },
    /// The broker the Hub's own host runs beside the Hub, before any node holds `nats`.
    LegacyColocated,
}

impl Target {
    pub const USAGE: &str =
        "usage: orbit-hub broker-probe --node <name> [--owner hub|external] [--ca <root.pem>]
       orbit-hub broker-probe --legacy-colocated [--ca <root.pem>]";

    /// Parses `--node <name> [--owner hub|external]` or `--legacy-colocated`.
    ///
    /// # Errors
    /// Answers [`Target::USAGE`] for anything else.
    pub fn parse(args: &[String]) -> Result<Self, &'static str> {
        let mut node = None;
        let mut owner = None;
        let mut legacy = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--node" => node = Some(args.next().ok_or(Self::USAGE)?.clone()),
                "--owner" => {
                    owner = Some(match args.next().map(String::as_str) {
                        Some("hub") => BrokerOwner::Hub,
                        Some("external") => BrokerOwner::External,
                        _ => return Err(Self::USAGE),
                    });
                }
                "--legacy-colocated" => legacy = true,
                _ => return Err(Self::USAGE),
            }
        }
        match (node, owner, legacy) {
            (Some(node), owner, false) if orbit_proto::is_subject_token(&node) => Ok(Self::Node {
                node,
                owner: owner.unwrap_or(BrokerOwner::External),
            }),
            (None, None, true) => Ok(Self::LegacyColocated),
            _ => Err(Self::USAGE),
        }
    }
}

/// What the probe reads its expectations from. The CLI builds it from the Hub's environment.
pub struct Inputs {
    pub db_path: std::path::PathBuf,
    pub broker: EffectiveBroker,
    pub keys: Keys,
    pub subject_prefix: String,
    /// `ORBIT_REALTIME_URL`, when the broker must also serve WebSockets.
    pub realtime_url: Option<url::Url>,
    /// An extra root certificate (PEM file) for a `tls://` broker URL.
    pub root_certificate: Option<std::path::PathBuf>,
}

/// One failed expectation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Failure {
    pub code: &'static str,
    pub detail: String,
}

fn fail(code: &'static str, detail: impl Into<String>) -> Failure {
    Failure {
        code,
        detail: detail.into(),
    }
}

/// The outcome of one of the five checks.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<&'static str, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    /// An earlier check failed, so this one could not run.
    Skipped,
}

impl Check {
    fn new(
        name: &'static str,
        failures: Vec<Failure>,
        facts: BTreeMap<&'static str, Value>,
    ) -> Self {
        let status = if failures.is_empty() {
            Status::Passed
        } else {
            Status::Failed
        };
        Self {
            name,
            status,
            failures,
            facts,
        }
    }

    fn skipped(name: &'static str) -> Self {
        Self {
            name,
            status: Status::Skipped,
            failures: Vec::new(),
            facts: BTreeMap::new(),
        }
    }

    fn passed(&self) -> bool {
        self.status == Status::Passed
    }
}

/// The names of the five checks, in the order they run.
pub const CHECKS: [&str; 5] = ["owner", "service", "endpoint", "config", "jetstream"];

/// The probe's answer: every check, in order. It passed only when all five passed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    pub passed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Why the probe stopped before its checks ended, such as its time running out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    pub checks: Vec<Check>,
}

impl Report {
    fn new(node: Option<String>, mut checks: Vec<Check>) -> Self {
        for name in CHECKS.iter().skip(checks.len()) {
            checks.push(Check::skipped(name));
        }
        Self {
            passed: checks.len() == CHECKS.len() && checks.iter().all(Check::passed),
            node,
            error: None,
            checks,
        }
    }

    fn stopped(error: Failure) -> Self {
        Self {
            error: Some(error),
            ..Self::new(None, Vec::new())
        }
        .failed()
    }

    fn failed(mut self) -> Self {
        self.passed = false;
        self
    }

    /// The report as one JSON document, with credentials and every value in `secrets` redacted.
    pub fn render(&self, secrets: &[String]) -> String {
        let text = serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_owned());
        let text = orbit_redact::redact_credentials(&text);
        orbit_redact::redact_values(&text, secrets) + "\n"
    }
}

// ---- 1. owner ---------------------------------------------------------------------------------------------------

/// The fleet's role holders as the database records them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fleet {
    /// Nodes that hold `nats`, counted like [`crate::db::other_role_holder`] counts a holder.
    pub nats: Vec<String>,
    /// Nodes that hold `hub`.
    pub hub: Vec<String>,
    /// Each holder's public seal key, when it has checked in.
    pub seal_keys: BTreeMap<String, String>,
}

/// Reads the fleet's `nats` and `hub` holders from the database at `path`, opened read-only. A missing file is an
/// error: the probe needs the Hub's records.
///
/// # Errors
/// Fails when the file is missing or cannot be read.
pub fn read_fleet(path: &Path) -> anyhow::Result<Fleet> {
    use rusqlite::OpenFlags;

    anyhow::ensure!(
        path.exists(),
        "no Hub database at {}; set ORBIT_DB",
        path.display()
    );
    let read = || -> rusqlite::Result<Fleet> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let mut fleet = Fleet::default();
        let mut holders = conn.prepare(&format!(
            "SELECT (SELECT name FROM nodes WHERE id = r.node), r.role, n.seal_key
             FROM node_roles r
             JOIN nodes n ON n.id = r.node
             WHERE r.role IN ('nats', '{HUB_ROLE}', '{LEGACY_HUB_ROLE}')
               AND (r.status != 'failed' OR n.seal_key IS NOT NULL OR n.version IS NOT NULL OR r.role = 'nats')
             ORDER BY (SELECT name FROM nodes WHERE id = r.node)",
        ))?;
        let rows = holders.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (node, role, seal_key) = row?;
            if let Some(key) = seal_key {
                fleet.seal_keys.insert(node.clone(), key);
            }
            match role.as_str() {
                "nats" => fleet.nats.push(node),
                _ => fleet.hub.push(node),
            }
        }
        Ok(fleet)
    };
    read().map_err(|err| anyhow::anyhow!("read the fleet's roles from {}: {err}", path.display()))
}

/// Check 1. Answers the node whose broker the probe inspects, with its seal key, when the owner and the role holders
/// are as `target` expects.
pub fn check_owner(
    broker: &EffectiveBroker,
    fleet: &Fleet,
    target: &Target,
) -> (Check, Option<(String, String)>) {
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    facts.insert("owner", json!(broker.owner().as_str()));
    facts.insert(
        "source",
        json!(format!("{:?}", broker.source()).to_lowercase()),
    );
    facts.insert("nats_holders", json!(fleet.nats));
    let (expected_owner, node) = match target {
        Target::Node { node, owner } => {
            match fleet.nats.as_slice() {
                [holder] if holder == node => {}
                [] => failures.push(fail(
                    "owner.no_nats_holder",
                    format!("no node holds the nats role; expected {node}"),
                )),
                [holder] => failures.push(fail(
                    "owner.other_nats_holder",
                    format!("{holder} holds the nats role, not {node}"),
                )),
                holders => failures.push(fail(
                    "owner.many_nats_holders",
                    format!(
                        "{} nodes hold the nats role: {}",
                        holders.len(),
                        holders.join(", ")
                    ),
                )),
            }
            (*owner, Some(node.clone()))
        }
        Target::LegacyColocated => {
            facts.insert("hub_holders", json!(fleet.hub));
            if !fleet.nats.is_empty() {
                failures.push(fail(
                    "owner.nats_holder_present",
                    format!(
                        "{} holds the nats role, so the broker is not the legacy co-located one",
                        fleet.nats.join(", ")
                    ),
                ));
            }
            let node = match fleet.hub.as_slice() {
                [hub] => Some(hub.clone()),
                holders => {
                    failures.push(fail(
                        "owner.no_single_hub",
                        format!(
                            "a legacy co-located broker runs on the single Hub node, but {} nodes hold the Hub's role",
                            holders.len()
                        ),
                    ));
                    None
                }
            };
            (BrokerOwner::Hub, node)
        }
    };
    if broker.owner() != expected_owner {
        failures.push(fail(
            "owner.mismatch",
            format!(
                "the Hub's broker settings name owner {}, not {}",
                broker.owner().as_str(),
                expected_owner.as_str()
            ),
        ));
    }
    let seal_key = node.as_ref().and_then(|n| fleet.seal_keys.get(n));
    if let Some(node) = &node
        && seal_key.is_none()
    {
        failures.push(fail(
            "owner.not_checked_in",
            format!("{node} has no seal key yet, so its Orbit Agent cannot be asked"),
        ));
    }
    if let Some(node) = &node {
        facts.insert("node", json!(node));
    }
    let target = match (&node, seal_key) {
        (Some(node), Some(key)) if failures.is_empty() => Some((node.clone(), key.clone())),
        _ => None,
    };
    (Check::new("owner", failures, facts), target)
}

// ---- 2. service -------------------------------------------------------------------------------------------------

/// Check 2: the unit runs the pinned binary from its `ExecStart=` and reads the role's config file.
pub fn check_service(inspection: &BrokerInspection) -> Check {
    let pinned = nats::NATS_SERVER_LINUX_AMD64_EXECUTABLE_SHA256;
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    facts.insert("unit", json!(inspection.unit));
    facts.insert("main_pid", json!(inspection.main_pid));
    facts.insert("exec_start", json!(inspection.exec_start));
    facts.insert("exec_start_resolved", json!(inspection.exec_start_resolved));
    facts.insert("executable", json!(inspection.executable));
    facts.insert("executable_sha256", json!(inspection.executable_sha256));
    facts.insert("args", json!(inspection.args));
    facts.insert("config_path", json!(inspection.config_path));
    if inspection.unit != UNIT {
        failures.push(fail(
            "service.unit",
            format!("the Orbit Agent read {}, not {UNIT}", inspection.unit),
        ));
    }
    if inspection.main_pid.is_none() {
        failures.push(fail(
            "service.inactive",
            format!("{UNIT} has no running main process"),
        ));
    }
    match inspection.exec_start.as_deref() {
        None => failures.push(fail(
            "service.no_unit_file",
            format!("{UNIT} has no unit file"),
        )),
        Some(program) if program.rsplit('/').next() != Some("nats-server") => failures.push(fail(
            "service.foreign_program",
            format!("{UNIT} runs {program}, not nats-server"),
        )),
        Some(program) => {
            // The kernel names the main process's executable with every symlink resolved, so it is compared with the
            // unit's program as the node resolves it, never with the literal `ExecStart=` path.
            if inspection.main_pid.is_some()
                && (inspection.exec_start_resolved.is_none()
                    || inspection.executable != inspection.exec_start_resolved)
            {
                failures.push(fail(
                    "service.executable_mismatch",
                    format!(
                        "the main process runs {}, not the unit's {program}",
                        inspection
                            .executable
                            .as_deref()
                            .unwrap_or("an unreadable executable")
                    ),
                ));
            }
        }
    }
    if inspection.main_pid.is_some() && inspection.executable_sha256.as_deref() != Some(pinned) {
        failures.push(fail(
            "service.unpinned_binary",
            format!(
                "the running broker is not nats-server {} ({pinned})",
                nats::NATS_SERVER_VERSION
            ),
        ));
    }
    if inspection.config_path.as_deref() != Some(CONFIG) {
        failures.push(fail(
            "service.config_path",
            format!(
                "the broker reads {}, not {CONFIG}",
                inspection
                    .config_path
                    .as_deref()
                    .unwrap_or("no config file")
            ),
        ));
    }
    Check::new("service", failures, facts)
}

// ---- 3. endpoint ------------------------------------------------------------------------------------------------

/// What one authenticated connection saw.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Endpoint {
    pub url: String,
    pub server_id: String,
    pub server_name: String,
    pub version: String,
    pub tls_required: bool,
    pub auth_required: bool,
}

/// Check 3: both URLs admit the Hub, reach the same server, and `tls://` is served over TLS.
pub fn check_endpoint(
    hub: &Result<Endpoint, String>,
    agent: &Result<Endpoint, String>,
    inspection: &BrokerInspection,
) -> Check {
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    for (role, endpoint) in [("hub", hub), ("agent", agent)] {
        match endpoint {
            Ok(e) => {
                facts.insert(
                    if role == "hub" {
                        "hub_url"
                    } else {
                        "agent_url"
                    },
                    json!(e),
                );
                if e.url.starts_with("tls://") && !e.tls_required {
                    failures.push(fail(
                        "endpoint.no_tls",
                        format!(
                            "{} is a tls:// URL, but the server does not require TLS",
                            e.url
                        ),
                    ));
                }
                if !e.auth_required {
                    failures.push(fail(
                        "endpoint.unauthenticated",
                        format!("{} admits clients without authentication", e.url),
                    ));
                }
                if e.version != nats::NATS_SERVER_VERSION {
                    failures.push(fail(
                        "endpoint.version",
                        format!(
                            "{} runs nats-server {}, not {}",
                            e.url,
                            e.version,
                            nats::NATS_SERVER_VERSION
                        ),
                    ));
                }
                if let Some(name) = &inspection.server_name
                    && &e.server_name != name
                {
                    failures.push(fail(
                        "endpoint.identity",
                        format!(
                            "{} answers as server {}, but the node's broker is {name}",
                            e.url, e.server_name
                        ),
                    ));
                }
            }
            Err(err) => failures.push(fail(
                "endpoint.unreachable",
                format!("the {role} URL does not admit the Hub: {err}"),
            )),
        }
    }
    if let (Ok(hub), Ok(agent)) = (hub, agent)
        && hub.server_id != agent.server_id
    {
        failures.push(fail(
            "endpoint.split",
            format!(
                "{} and {} reach different servers ({} and {})",
                hub.url, agent.url, hub.server_id, agent.server_id
            ),
        ));
    }
    Check::new("endpoint", failures, facts)
}

// ---- 4. config --------------------------------------------------------------------------------------------------

/// The listeners the broker must have, from the agents' URL and the realtime URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedListeners {
    /// The agents' URL host, when it is an IP address, and port.
    pub client: (Option<IpAddr>, u16),
    /// The realtime URL's port, when the broker serves WebSockets.
    pub websocket: Option<u16>,
}

impl ExpectedListeners {
    /// # Errors
    /// Fails when the agents' URL has no port.
    pub fn of(agent_url: &str, realtime: Option<&url::Url>) -> Result<Self, String> {
        let addr = agent_url
            .parse::<async_nats::ServerAddr>()
            .map_err(|e| format!("the agents' URL is invalid: {e}"))?;
        let host = addr.host().trim_matches(['[', ']']);
        Ok(Self {
            client: (host.parse().ok(), addr.port()),
            websocket: realtime.and_then(url::Url::port_or_known_default),
        })
    }

    fn ports(&self) -> Vec<u16> {
        let mut ports = vec![self.client.1];
        ports.extend(self.websocket);
        ports
    }
}

/// SHA-256 over an authorization's public parts: the callout issuer and the sorted nkey users.
pub fn authorization_fingerprint(issuer: &str, users: &[String]) -> String {
    let users: BTreeSet<&str> = users.iter().map(String::as_str).collect();
    let mut hash = Sha256::new();
    hash.update(format!("account={}\nissuer={issuer}\n", nats::ACCOUNT));
    for user in users {
        hash.update(format!("user={user}\n"));
    }
    hex(&hash.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Check 4: listeners, the authorization's public fingerprint, and the WebSocket TLS settings.
pub fn check_config(
    inspection: &BrokerInspection,
    expected: &ExpectedListeners,
    authorization: &nats::Authorization,
) -> Check {
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    facts.insert("listeners", json!(inspection.listeners));
    facts.insert("config_sha256", json!(inspection.config_sha256));
    if inspection.config_sha256.is_none() {
        failures.push(fail(
            "config.unreadable",
            format!("{CONFIG} cannot be read"),
        ));
    }
    let listens = |ip: Option<IpAddr>, port: u16| {
        inspection.listeners.iter().any(|l| {
            l.port() == port && (l.ip().is_unspecified() || ip.is_none_or(|ip| ip == l.ip()))
        })
    };
    let (ip, port) = expected.client;
    if !listens(ip, port) {
        failures.push(fail(
            "config.client_listener",
            format!(
                "the broker does not listen on {} for agents",
                ip.map_or(format!("port {port}"), |ip| SocketAddr::new(ip, port)
                    .to_string())
            ),
        ));
    }
    if let Some(port) = expected.websocket
        && !listens(None, port)
    {
        failures.push(fail(
            "config.websocket_listener",
            format!("the broker does not listen on the realtime URL's port {port}"),
        ));
    }
    if !inspection.foreign.is_empty() {
        let held: Vec<String> = inspection.foreign.iter().map(ToString::to_string).collect();
        failures.push(fail(
            "config.foreign_listener",
            format!("another process holds the broker's {}", held.join(", ")),
        ));
    }
    let users: Vec<String> = authorization
        .users()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let want = authorization_fingerprint(&authorization.issuer, &users);
    facts.insert("expected_authorization_sha256", json!(want));
    facts.insert("issuer", json!(inspection.issuer));
    facts.insert("users", json!(inspection.users));
    match &inspection.issuer {
        Some(issuer) => {
            let have = authorization_fingerprint(issuer, &inspection.users);
            facts.insert("authorization_sha256", json!(have));
            if have != want {
                failures.push(fail(
                    "config.authorization",
                    "the broker's authorization does not name exactly the fleet's issuer and the Hub's users",
                ));
            }
        }
        None => failures.push(fail(
            "config.authorization",
            "the broker's config names no auth callout issuer",
        )),
    }
    facts.insert("websocket_cert_file", json!(inspection.websocket_cert_file));
    facts.insert(
        "websocket_certificate_sha256",
        json!(inspection.websocket_certificate_sha256),
    );
    match (expected.websocket, &inspection.websocket_certificate_sha256) {
        (Some(_), None) => failures.push(fail(
            "config.websocket_tls",
            "ORBIT_REALTIME_URL is set, but the broker serves no readable WebSocket TLS certificate",
        )),
        (None, Some(_)) => failures.push(fail(
            "config.websocket_tls",
            "the broker serves WebSockets, but ORBIT_REALTIME_URL is not set",
        )),
        _ => {}
    }
    Check::new("config", failures, facts)
}

// ---- 5. jetstream -----------------------------------------------------------------------------------------------

/// What the account's JetStream `INFO` requests answered.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct JetStream {
    /// Bytes of file storage the account uses.
    pub storage: u64,
    pub streams: usize,
    /// Each expected stream's storage (`file` or `memory`), or `None` when it is missing.
    pub expected: BTreeMap<String, Option<String>>,
}

/// Check 5: the store directory and its owner, and the orders and receipts streams on file storage.
pub fn check_jetstream(inspection: &BrokerInspection, js: &Result<JetStream, String>) -> Check {
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    facts.insert("store_dir", json!(inspection.store_dir));
    facts.insert("store_owner", json!(inspection.store_owner));
    if !inspection.jetstream {
        failures.push(fail(
            "jetstream.disabled",
            format!("{CONFIG} does not enable JetStream"),
        ));
    }
    if inspection.store_dir.as_deref() != Some(nats::STORE_DIR) {
        failures.push(fail(
            "jetstream.store_dir",
            format!(
                "the broker keeps JetStream at {}, not {}",
                inspection
                    .store_dir
                    .as_deref()
                    .unwrap_or("nats-server's default"),
                nats::STORE_DIR
            ),
        ));
    }
    if inspection.store_owner.as_deref() != Some(STORE_OWNER) {
        failures.push(fail(
            "jetstream.store_owner",
            format!(
                "{} is {}, not owned by {STORE_OWNER}",
                nats::STORE_DIR,
                inspection
                    .store_owner
                    .as_deref()
                    .map_or("missing".to_owned(), |o| format!("owned by {o}"))
            ),
        ));
    }
    match js {
        Ok(js) => {
            facts.insert("account", json!(js));
            for (name, storage) in &js.expected {
                match storage.as_deref() {
                    Some("file") => {}
                    Some(other) => failures.push(fail(
                        "jetstream.not_persistent",
                        format!("stream {name} keeps its messages in {other}, not on file"),
                    )),
                    None => failures.push(fail(
                        "jetstream.stream_missing",
                        format!("the account has no stream {name}"),
                    )),
                }
            }
        }
        Err(err) => failures.push(fail(
            "jetstream.unavailable",
            format!("the account's JetStream cannot be read: {err}"),
        )),
    }
    Check::new("jetstream", failures, facts)
}

// ---- the probe --------------------------------------------------------------------------------------------------

/// The bounded, read-only client: the nkey the Hub connects with, at most [`CONNECT_TIMEOUT`] to connect and one reconnect.
async fn connect(inputs: &Inputs, url: &str) -> Result<(async_nats::Client, Endpoint), String> {
    let mut options = async_nats::ConnectOptions::with_nkey(inputs.keys.connect_seed())
        .name("orbit-hub-broker-probe")
        .connection_timeout(CONNECT_TIMEOUT)
        .request_timeout(Some(REQUEST_TIMEOUT))
        .max_reconnects(1);
    if let Some(root) = &inputs.root_certificate {
        options = options.add_root_certificates(root.clone());
    }
    let client = tokio::time::timeout(CONNECT_TIMEOUT * 2, options.connect(url))
        .await
        .map_err(|_| format!("no connection within {}s", (CONNECT_TIMEOUT * 2).as_secs()))?
        .map_err(|e| e.to_string())?;
    let info = client.server_info();
    let endpoint = Endpoint {
        url: url.to_owned(),
        server_id: info.server_id,
        server_name: info.server_name,
        version: info.version,
        tls_required: info.tls_required,
        auth_required: info.auth_required,
    };
    Ok((client, endpoint))
}

/// The sealed `nats.inspect` call to `node`'s Orbit Agent over the probe's own client.
async fn inspect(
    client: &async_nats::Client,
    prefix: &str,
    node: &str,
    seal_key: &str,
    ports: Vec<u16>,
) -> Result<BrokerInspection, String> {
    let call = BrokerInspect { ports };
    let expires_at = chrono::Utc::now()
        + chrono::Duration::from_std(REQUEST_TIMEOUT)
            .unwrap_or_else(|_| chrono::Duration::seconds(10));
    let request = rpc::request(&call, node, seal_key, expires_at)
        .map_err(|e| format!("seal the call for node {node}: {e}"))?;
    match rpc::send::<BrokerInspect>(client, prefix, node, &request, REQUEST_TIMEOUT).await {
        Ok(answer) => answer.into_result(),
        Err(err) => Err(format!("node {node}: {err}")),
    }
}

/// The account's JetStream facts, from `INFO` requests only.
async fn jetstream(client: &async_nats::Client, prefix: &str) -> Result<JetStream, String> {
    let js = async_nats::jetstream::new(client.clone());
    let account = js.query_account().await.map_err(|e| e.to_string())?;
    let mut expected = BTreeMap::new();
    for name in [
        orbit_proto::stream::orders(prefix),
        orbit_proto::stream::receipts(prefix),
    ] {
        let storage = match js.get_stream(&name).await {
            Ok(stream) => Some(
                match stream.cached_info().config.storage {
                    async_nats::jetstream::stream::StorageType::File => "file",
                    async_nats::jetstream::stream::StorageType::Memory => "memory",
                }
                .to_owned(),
            ),
            Err(err)
                if matches!(
                    err.kind(),
                    async_nats::jetstream::context::GetStreamErrorKind::JetStream(e)
                        if e.error_code() == async_nats::jetstream::ErrorCode::STREAM_NOT_FOUND
                ) =>
            {
                None
            }
            Err(err) => return Err(format!("stream {name}: {err}")),
        };
        expected.insert(name, storage);
    }
    Ok(JetStream {
        storage: account.storage,
        streams: account.streams,
        expected,
    })
}

/// A read of the broker's host in this process, such as [`local_inspection`].
pub type LocalRead = dyn Fn(&BrokerInspect) -> Result<BrokerInspection, String> + Sync;

/// How the probe reads the broker's host.
pub enum HostRead<'a> {
    /// The node's Orbit Agent answers the sealed `nats.inspect` call over the probe's own client.
    Agent {
        /// The node's public seal key.
        seal_key: String,
    },
    /// The serving Hub's own host, which runs no Orbit Agent, read in this process ([`local_inspection`]).
    Local(&'a LocalRead),
}

impl std::fmt::Debug for HostRead<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent { .. } => f.write_str("Agent"),
            Self::Local(_) => f.write_str("Local"),
        }
    }
}

/// Runs the five checks in order; a failed check skips the ones that need it. Changes nothing anywhere.
pub async fn probe(inputs: &Inputs, target: &Target) -> Report {
    let fleet = match read_fleet(&inputs.db_path) {
        Ok(fleet) => fleet,
        Err(err) => return unreadable(&err),
    };
    let (owner, holder) = check_owner(&inputs.broker, &fleet, target);
    let Some((node, seal_key)) = holder else {
        return Report::new(None, vec![owner]);
    };
    host_checks(
        inputs,
        node,
        HostRead::Agent { seal_key },
        vec![owner],
        false,
    )
    .await
}

fn unreadable(err: &anyhow::Error) -> Report {
    let check = Check::new(
        "owner",
        vec![fail("owner.unreadable", format!("{err:#}"))],
        BTreeMap::new(),
    );
    Report::new(None, vec![check])
}

/// Checks 2 to 5 on `node`'s broker, read through `read`. With `adopting`, the Hub's URL must also reach a port the
/// inspected broker process itself listens on, so the endpoint and the host read are one broker.
async fn host_checks(
    inputs: &Inputs,
    node: String,
    read: HostRead<'_>,
    mut checks: Vec<Check>,
    adopting: bool,
) -> Report {
    let expected =
        match ExpectedListeners::of(inputs.broker.agent_url(), inputs.realtime_url.as_ref()) {
            Ok(expected) => expected,
            Err(err) => {
                checks.push(Check::new(
                    "service",
                    vec![fail("service.agent_url", err)],
                    BTreeMap::new(),
                ));
                return Report::new(Some(node), checks);
            }
        };
    let hub = connect(inputs, inputs.broker.hub_url()).await;
    let Ok((client, hub_endpoint)) = &hub else {
        let err = hub.as_ref().err().cloned().unwrap_or_default();
        checks.push(Check::new(
            "service",
            vec![fail(
                "service.unreachable",
                format!("the Hub's URL does not admit the Hub, so the broker's host cannot be read: {err}"),
            )],
            BTreeMap::new(),
        ));
        return Report::new(Some(node), checks);
    };
    let read = match read {
        HostRead::Agent { seal_key } => {
            inspect(
                client,
                &inputs.subject_prefix,
                &node,
                &seal_key,
                expected.ports(),
            )
            .await
        }
        HostRead::Local(read) => read(&BrokerInspect {
            ports: expected.ports(),
        }),
    };
    let inspection = match read {
        Ok(inspection) => inspection,
        Err(err) => {
            checks.push(Check::new(
                "service",
                vec![fail("service.inspection", err)],
                BTreeMap::new(),
            ));
            return Report::new(Some(node), checks);
        }
    };
    checks.push(check_service(&inspection));
    let agent = if inputs.broker.agent_url() == inputs.broker.hub_url() {
        Ok(hub_endpoint.clone())
    } else {
        connect(inputs, inputs.broker.agent_url())
            .await
            .map(|(agent_client, endpoint)| {
                drop(agent_client);
                endpoint
            })
    };
    let mut endpoint = check_endpoint(&Ok(hub_endpoint.clone()), &agent, &inspection);
    if adopting {
        check_adopted_endpoint(&mut endpoint, inputs.broker.hub_url(), &inspection);
    }
    checks.push(endpoint);
    checks.push(check_config(
        &inspection,
        &expected,
        &inputs.keys.authorization(),
    ));
    let js = jetstream(client, &inputs.subject_prefix).await;
    checks.push(check_jetstream(&inspection, &js));
    Report::new(Some(node), checks)
}

// ---- adoption ---------------------------------------------------------------------------------------------------

/// The broker `orbit-hub broker-adopt` would record: the node that runs it, how its host is read, and the
/// settings to record. [`Inputs::broker`] carries the candidate settings' URLs, which the probe checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adoption {
    pub node: String,
    /// Whether the node is the agentless serving Hub, read locally; otherwise its Orbit Agent answers.
    pub local: bool,
    /// The node's public seal key, for an Orbit Agent read.
    pub seal_key: Option<String>,
}

/// Check 1 for adoption: no node but `adoption.node` holds `nats` (any status, as the singleton index counts it),
/// and the node's host can be read: an Orbit Agent that checked in, or the serving Hub itself.
pub fn check_adoption_owner(fleet: &Fleet, adoption: &Adoption) -> Check {
    let mut failures = Vec::new();
    let mut facts = BTreeMap::new();
    facts.insert("node", json!(adoption.node));
    facts.insert("nats_holders", json!(fleet.nats));
    facts.insert(
        "host_read",
        json!(if adoption.local {
            "local"
        } else {
            "technician"
        }),
    );
    let others: Vec<&String> = fleet.nats.iter().filter(|n| **n != adoption.node).collect();
    if !others.is_empty() {
        failures.push(fail(
            "owner.other_nats_holder",
            format!(
                "{} holds the nats role, so {} cannot be adopted",
                others
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                adoption.node
            ),
        ));
    }
    if !adoption.local && adoption.seal_key.is_none() {
        failures.push(fail(
            "owner.not_checked_in",
            format!(
                "{} has no seal key yet, so its Orbit Agent cannot be asked",
                adoption.node
            ),
        ));
    }
    Check::new("owner", failures, facts)
}

/// With adoption, the Hub's URL must reach a port of the inspected broker process: the endpoint the Hub
/// authenticated against and the broker read on the host are then one process.
fn check_adopted_endpoint(check: &mut Check, hub_url: &str, inspection: &BrokerInspection) {
    let port = hub_url
        .parse::<async_nats::ServerAddr>()
        .map(|addr| addr.port())
        .ok();
    if !port.is_some_and(|port| inspection.listeners.iter().any(|l| l.port() == port)) {
        check.failures.push(fail(
            "endpoint.not_this_broker",
            format!("{hub_url} is not a port the inspected broker process listens on"),
        ));
        check.status = Status::Failed;
    }
    if inspection.server_name.is_none() {
        check.failures.push(fail(
            "endpoint.no_server_name",
            format!("{CONFIG} sets no server_name, so the broker's identity cannot be matched"),
        ));
        check.status = Status::Failed;
    }
}

/// The five checks for an adoption, without the Hub's stored owner (adoption is what records it). Changes nothing.
pub async fn probe_adoption(
    inputs: &Inputs,
    adoption: &Adoption,
    local: Option<&LocalRead>,
) -> Report {
    let fleet = match read_fleet(&inputs.db_path) {
        Ok(fleet) => fleet,
        Err(err) => return unreadable(&err),
    };
    let owner = check_adoption_owner(&fleet, adoption);
    if !owner.passed() {
        return Report::new(Some(adoption.node.clone()), vec![owner]);
    }
    let read = match (adoption.local, local, &adoption.seal_key) {
        (true, Some(read), _) => HostRead::Local(read),
        (false, _, Some(seal_key)) => HostRead::Agent {
            seal_key: seal_key.clone(),
        },
        _ => {
            let check = Check::new(
                "service",
                vec![fail(
                    "service.no_host_read",
                    "the node's host cannot be read",
                )],
                BTreeMap::new(),
            );
            return Report::new(Some(adoption.node.clone()), vec![owner, check]);
        }
    };
    host_checks(inputs, adoption.node.clone(), read, vec![owner], true).await
}

/// [`probe_adoption`] within [`PROBE_TIMEOUT`].
pub async fn run_adoption(
    inputs: &Inputs,
    adoption: &Adoption,
    local: Option<&LocalRead>,
) -> Report {
    match tokio::time::timeout(PROBE_TIMEOUT, probe_adoption(inputs, adoption, local)).await {
        Ok(report) => report,
        Err(_) => Report::stopped(fail(
            "probe.timed_out",
            format!(
                "the probe did not finish within {}s",
                PROBE_TIMEOUT.as_secs()
            ),
        )),
    }
}

/// Reads the broker on this host, as the serving Hub without an Orbit Agent: `systemctl show` for the unit's main
/// process, and [`orbit_broker_inspect::inspect`] for the rest. Reads only; needs root to read the broker's sockets.
///
/// # Errors
/// Fails when `systemctl` or the host's `/proc` cannot be read.
pub fn local_inspection(call: &BrokerInspect) -> Result<BrokerInspection, String> {
    let mut command = orbit_command::BoundedCommand::new("systemctl", Duration::from_secs(30));
    command
        .args(["show", "--property=ActiveState,MainPID", "--", UNIT])
        .discard_stderr()
        .on_overflow(orbit_command::Overflow::Kill);
    let out = command
        .run()
        .map_err(|e| format!("systemctl show {UNIT}: {e}"))?;
    let main_pid = local_main_pid(&String::from_utf8_lossy(&out.stdout));
    let store_uid = std::fs::read_to_string("/etc/passwd")
        .ok()
        .and_then(|passwd| orbit_broker_inspect::passwd_uid(&passwd, STORE_OWNER));
    orbit_broker_inspect::inspect(
        call,
        &orbit_broker_inspect::Paths::default(),
        Path::new("/proc"),
        main_pid,
        store_uid,
    )
}

/// The main process of an `active` unit from `systemctl show --property=ActiveState,MainPID` output.
pub fn local_main_pid(show: &str) -> Option<u32> {
    let field = |key: &str| {
        show.lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    };
    (field("ActiveState") == Some("active"))
        .then(|| field("MainPID")?.parse().ok())
        .flatten()
        .filter(|pid| *pid > 0)
}

/// [`probe`] within [`PROBE_TIMEOUT`].
pub async fn run(inputs: &Inputs, target: &Target) -> Report {
    match tokio::time::timeout(PROBE_TIMEOUT, probe(inputs, target)).await {
        Ok(report) => report,
        Err(_) => Report::stopped(fail(
            "probe.timed_out",
            format!(
                "the probe did not finish within {}s",
                PROBE_TIMEOUT.as_secs()
            ),
        )),
    }
}

#[cfg(test)]
#[path = "broker_probe_tests.rs"]
mod tests;
