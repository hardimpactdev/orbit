//! Split production internal LAN service bridging (Inertia SSR and Laravel Nightwatch).
//!
//! In a split production Instance, `worker_node` runs Processes (including Inertia SSR and
//! Laravel Nightwatch) while `instance.node` runs FrankenPHP. This module detects those services
//! from the planned Processes, allocates non-colliding two-slot host ports on `worker_node`,
//! builds the web container's `.env` overrides, and merges the managed `/etc/hosts` entry and
//! Incus NIC ACL allow rules into the web container's `Access` document.

use std::net::{IpAddr, Ipv4Addr};

use orbit_proto::action;
use orbit_proto::production::{ExposedService, ExposedServiceKind, ReleaseRole};
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::db;
use crate::db::processes::Process;
use crate::firewall::exposures::EndpointNode;
use crate::lan::{PeerAddress, peer_host};
use crate::operations::kinds::PROCESS_RUNNING;
use crate::operations::{JobError, db_err, send_action, send_step};

/// Default local TCP port for Inertia SSR when neither `INERTIA_SSR_URL` nor `--port` names one.
pub const DEFAULT_SSR_PORT: u16 = 13_714;

/// Default local TCP port for the Laravel Nightwatch agent when `NIGHTWATCH_INGEST_URI` omits one.
pub const DEFAULT_NIGHTWATCH_PORT: u16 = 2_407;

/// Base host TCP port on `worker_node` for split SSR proxy devices (`20000..=23999`).
pub const SSR_HOST_PORT_BASE: u16 = 20_000;

/// Base host TCP port on `worker_node` for split Nightwatch proxy devices (`24000..=27999`).
pub const NIGHTWATCH_HOST_PORT_BASE: u16 = 24_000;

/// Number of per-instance two-slot port buckets (`2000 * 2 = 4000` ports per service kind).
const PORT_BUCKETS: u64 = 2_000;

/// Default Incus peer HTTPS listener port on a split production web node (non-8443 so it never
/// collides with coexistence Caddy on `:8443`).
pub const DEFAULT_INCUS_PEER_PORT: u16 = 8_444;

/// Selects the Incus peer HTTPS port for a split production web node, starting at
/// [`DEFAULT_INCUS_PEER_PORT`] (`8444`) and bumping upward to avoid `8443` and the node's
/// configured Caddy HTTP/HTTPS listener ports (for example, coexistence Caddy on `8444` selects
/// `8445`).
#[must_use]
pub fn incus_peer_port(settings: &orbit_proto::RoleSettings) -> u16 {
    let http = settings
        .caddy_http_port
        .unwrap_or(orbit_proto::role_settings::DEFAULT_CADDY_HTTP_PORT);
    let https = settings
        .caddy_https_port
        .unwrap_or(orbit_proto::role_settings::DEFAULT_CADDY_HTTPS_PORT);
    let mut port = DEFAULT_INCUS_PEER_PORT;
    while port == 8_443 || port == http || port == https {
        port = port.saturating_add(1);
    }
    port
}

/// Two-slot alternation so an overlapping candidate worker release never binds the same host
/// TCP port as the still-serving previous live worker release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceSlot {
    /// Slot 0 (`base + bucket * 2`).
    Primary,
    /// Slot 1 (`base + bucket * 2 + 1`).
    Secondary,
}

impl ServiceSlot {
    /// Zero-based port offset within the Instance's two-port bucket.
    #[must_use]
    pub const fn index(self) -> u16 {
        match self {
            Self::Primary => 0,
            Self::Secondary => 1,
        }
    }

    /// The other slot, guaranteeing zero bind conflict with an active release in `self`.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary => Self::Primary,
        }
    }
}

/// Deterministic worker host port for Inertia SSR in `slot` (`20000..=23999`).
#[must_use]
pub fn ssr_host_port(instance_id: i64, slot: ServiceSlot) -> u16 {
    let bucket = u16::try_from(instance_id.unsigned_abs() % PORT_BUCKETS).unwrap_or(0);
    SSR_HOST_PORT_BASE + bucket * 2 + slot.index()
}

/// Deterministic worker host port for Nightwatch in `slot` (`24000..=27999`).
#[must_use]
pub fn nightwatch_host_port(instance_id: i64, slot: ServiceSlot) -> u16 {
    let bucket = u16::try_from(instance_id.unsigned_abs() % PORT_BUCKETS).unwrap_or(0);
    NIGHTWATCH_HOST_PORT_BASE + bucket * 2 + slot.index()
}

/// Infers which [`ServiceSlot`] a live release's `exposed_services` occupy, if any.
#[must_use]
pub fn slot_from_exposed(instance_id: i64, services: &[ExposedService]) -> Option<ServiceSlot> {
    for svc in services {
        let (primary, secondary) = match svc.kind {
            ExposedServiceKind::Ssr => (
                ssr_host_port(instance_id, ServiceSlot::Primary),
                ssr_host_port(instance_id, ServiceSlot::Secondary),
            ),
            ExposedServiceKind::Nightwatch => (
                nightwatch_host_port(instance_id, ServiceSlot::Primary),
                nightwatch_host_port(instance_id, ServiceSlot::Secondary),
            ),
        };
        if svc.host_port == primary {
            return Some(ServiceSlot::Primary);
        }
        if svc.host_port == secondary {
            return Some(ServiceSlot::Secondary);
        }
    }
    None
}

/// Picks the candidate release's slot: [`ServiceSlot::Primary`] when no previous live release
/// exposed any split service, otherwise the opposite slot of the previous live release.
#[must_use]
pub fn next_slot(instance_id: i64, previous_live_services: &[ExposedService]) -> ServiceSlot {
    slot_from_exposed(instance_id, previous_live_services)
        .map_or(ServiceSlot::Primary, ServiceSlot::opposite)
}

/// Managed hostname placed in the web container's `/etc/hosts` so `INERTIA_SSR_URL` uses a
/// `NO_PROXY`-exempt internal domain instead of a raw RFC1918 IP blocked by `orbit-proxy`.
#[must_use]
pub fn worker_hostname(instance_id: i64, domain_suffix: &str) -> String {
    format!("worker-{instance_id}.{domain_suffix}")
}

/// Systemd unit name inside the worker container for `process` (matching
/// `orbit_agent::executor::processes::unit::unit_name`).
#[must_use]
pub fn process_unit_name(name_prefix: &str, process_id: i64, name: &str) -> String {
    format!("{name_prefix}-process-{process_id}-{name}.service")
}

/// Detects running SSR and Nightwatch Processes from the Instance's planned Processes and builds
/// the worker's [`ExposedService`] list for `slot`.
#[must_use]
pub fn plan_exposed_services(
    instance_id: i64,
    name_prefix: &str,
    processes: &[Process],
    environment: &Map<String, Value>,
    worker_listen_ip: Ipv4Addr,
    web_peer_ip: Option<Ipv4Addr>,
    slot: ServiceSlot,
) -> Vec<ExposedService> {
    let mut services = Vec::new();
    let mut has_ssr = false;
    let mut has_nightwatch = false;

    for process in processes {
        if process.desired_state != PROCESS_RUNNING {
            continue;
        }
        let tokens = command_tokens(process.spec.get("command"));
        if !has_ssr && is_ssr_process(&process.name, &tokens) {
            has_ssr = true;
            let container_port = resolve_ssr_port(environment, &tokens);
            services.push(ExposedService {
                kind: ExposedServiceKind::Ssr,
                unit_name: process_unit_name(name_prefix, process.id, &process.name),
                listen_ip: worker_listen_ip,
                host_port: ssr_host_port(instance_id, slot),
                container_port,
                web_peer_ip,
            });
        } else if !has_nightwatch && is_nightwatch_process(&process.name, &tokens) {
            has_nightwatch = true;
            let container_port = resolve_nightwatch_port(environment);
            services.push(ExposedService {
                kind: ExposedServiceKind::Nightwatch,
                unit_name: process_unit_name(name_prefix, process.id, &process.name),
                listen_ip: worker_listen_ip,
                host_port: nightwatch_host_port(instance_id, slot),
                container_port,
                web_peer_ip,
            });
        }
    }

    services
}

/// Returns the web container's environment map with split SSR / Nightwatch overrides applied.
/// The worker container keeps the unmodified `base_env`.
#[must_use]
pub fn web_environment(
    base_env: &Map<String, Value>,
    instance_id: i64,
    domain_suffix: &str,
    worker_peer_ip: Ipv4Addr,
    services: &[ExposedService],
) -> Map<String, Value> {
    let mut env = base_env.clone();
    for svc in services {
        match svc.kind {
            ExposedServiceKind::Ssr => {
                let host = worker_hostname(instance_id, domain_suffix);
                env.insert(
                    "INERTIA_SSR_URL".into(),
                    Value::String(format!("http://{host}:{}", svc.host_port)),
                );
                env.insert(
                    "INERTIA_SSR_ENSURE_BUNDLE_EXISTS".into(),
                    Value::String("false".into()),
                );
                if !base_env
                    .get("INERTIA_SSR_TIMEOUT")
                    .is_some_and(|v| !v.is_null())
                {
                    env.insert("INERTIA_SSR_TIMEOUT".into(), Value::String("2".into()));
                }
            }
            ExposedServiceKind::Nightwatch => {
                env.insert(
                    "NIGHTWATCH_INGEST_URI".into(),
                    Value::String(format!("{worker_peer_ip}:{}", svc.host_port)),
                );
            }
        }
    }
    env
}

/// Merges split worker LAN endpoints (Incus NIC ACL `allow_tcp`) and the managed
/// `worker-<id>.<suffix>` `/etc/hosts` entry (for SSR) into a web container's `Access` JSON.
#[must_use]
pub fn merge_web_access(
    mut base_access: Value,
    instance_id: i64,
    domain_suffix: &str,
    worker_peer_ip: Ipv4Addr,
    services: &[ExposedService],
) -> Value {
    if services.is_empty() {
        return base_access;
    }
    let Some(obj) = base_access.as_object_mut() else {
        return base_access;
    };
    let mut endpoints = obj
        .get("endpoints")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut hosts = obj
        .get("hosts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let ip_str = worker_peer_ip.to_string();
    let mut needs_worker_host = false;
    for svc in services {
        endpoints.push(json!({
            "address": ip_str,
            "port": svc.host_port,
        }));
        if svc.kind == ExposedServiceKind::Ssr {
            needs_worker_host = true;
        }
    }
    if needs_worker_host {
        hosts.push(json!({
            "address": ip_str,
            "name": worker_hostname(instance_id, domain_suffix),
        }));
    }

    endpoints.sort_by_key(Value::to_string);
    endpoints.dedup();
    hosts.sort_by_key(Value::to_string);
    hosts.dedup();

    obj.insert("endpoints".into(), Value::Array(endpoints));
    obj.insert("hosts".into(), Value::Array(hosts));
    base_access
}

/// Resolved bidirectional IPv4 transport coordinates between a split production Instance's
/// `worker_node` and web node (`instance.node`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitPeers {
    /// Address `worker_node` uses to reach web `instance.node` (e.g. Incus `:8444` push).
    pub web_peer: PeerAddress,
    /// IPv4 address of web `instance.node` as seen by `worker_node`.
    pub web_peer_v4: Ipv4Addr,
    /// Incus peer HTTPS port on web `instance.node` (normally `8444`, bumped to avoid Caddy ports).
    pub web_incus_port: u16,
    /// Address web `instance.node` uses to reach `worker_node` (e.g. SSR / Nightwatch + Incus trust source).
    pub worker_peer: PeerAddress,
    /// IPv4 address of `worker_node` as seen by web `instance.node`.
    pub worker_peer_v4: Ipv4Addr,
}

/// Resolves bidirectional peer IPv4 addresses between `web_node` and `worker_node` using their
/// Cluster membership, `lan_ip`, and `wireguard_ip`. Returns `deployment.peer_unreachable` if
/// either direction cannot be resolved to a reachable IPv4 address.
pub async fn resolve_split_peers(
    web_node: &str,
    worker_node: &str,
) -> Result<SplitPeers, JobError> {
    let web_row = db::get_node(web_node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "deployment.peer_unreachable",
                format_args!("web node {web_node} is missing"),
            )
        })?;
    let worker_row = db::get_node(worker_node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "deployment.peer_unreachable",
                format_args!("worker node {worker_node} is missing"),
            )
        })?;
    let web_mem = db::clusters::membership(web_node).await.map_err(db_err)?;
    let worker_mem = db::clusters::membership(worker_node)
        .await
        .map_err(db_err)?;
    let web_cluster = web_mem.as_ref().and_then(|m| m.cluster_id);
    let worker_cluster = worker_mem.as_ref().and_then(|m| m.cluster_id);

    let web_peer = peer_host(
        worker_cluster,
        worker_row.lan_ip.as_deref(),
        web_cluster,
        web_row.lan_ip.as_deref(),
        web_row.wireguard_ip.as_deref(),
    )
    .ok_or_else(|| {
        JobError::coded(
            "deployment.peer_unreachable",
            format_args!(
                "worker node {worker_node} has no LAN or WireGuard route to web node {web_node}"
            ),
        )
    })?;
    let worker_peer = peer_host(
        web_cluster,
        web_row.lan_ip.as_deref(),
        worker_cluster,
        worker_row.lan_ip.as_deref(),
        worker_row.wireguard_ip.as_deref(),
    )
    .ok_or_else(|| {
        JobError::coded(
            "deployment.peer_unreachable",
            format_args!(
                "web node {web_node} has no LAN or WireGuard route to worker node {worker_node}"
            ),
        )
    })?;

    let IpAddr::V4(web_peer_v4) = web_peer.ip else {
        return Err(JobError::coded(
            "deployment.peer_unreachable",
            format_args!(
                "web node {web_node} resolved to non-IPv4 peer address {}",
                web_peer.ip
            ),
        ));
    };
    let IpAddr::V4(worker_peer_v4) = worker_peer.ip else {
        return Err(JobError::coded(
            "deployment.peer_unreachable",
            format_args!(
                "worker node {worker_node} resolved to non-IPv4 peer address {}",
                worker_peer.ip
            ),
        ));
    };

    Ok(SplitPeers {
        web_peer,
        web_peer_v4,
        web_incus_port: incus_peer_port(&web_row.settings),
        worker_peer,
        worker_peer_v4,
    })
}

/// What the two nodes of a split Instance reach of each other by a release, for the admission of all its ways
/// (`firewall::paths`): the order that brings them comes long after the first one that stops something.
#[derive(Debug, Clone, Copy)]
pub struct PeerWays<'a> {
    pub web_node: &'a str,
    pub worker_node: &'a str,
    pub peers: &'a SplitPeers,
    /// The services of the worker's release, which the web side dials ([`merge_web_access`]).
    pub services: &'a [ExposedService],
    /// The ports that they can be on when nobody tells those services ([`possible_ports`]).
    pub untold: &'a [u16],
    /// Whether the worker gets to the Incus of the web node, where a deploy pushes the workspace.
    pub pushes: bool,
}

impl PeerWays<'_> {
    /// The endpoints that the web side dials on the worker.
    #[must_use]
    pub fn to_worker(&self) -> Vec<EndpointNode> {
        let ports = self.services.iter().map(|svc| svc.host_port);
        ports.map(|port| self.on_worker(port)).collect()
    }

    /// The endpoints of the worker that the web side may dial, for all that anybody knows.
    #[must_use]
    pub fn may_be_on_worker(&self) -> Vec<EndpointNode> {
        let ports = self.untold.iter();
        ports.map(|&port| self.on_worker(port)).collect()
    }

    fn on_worker(&self, port: u16) -> EndpointNode {
        EndpointNode {
            node: self.worker_node.to_owned(),
            address: self.peers.worker_peer_v4.to_string(),
            port,
        }
    }

    /// The endpoint that the worker dials on the web node.
    #[must_use]
    pub fn to_web(&self) -> Option<EndpointNode> {
        self.pushes.then(|| EndpointNode {
            node: self.web_node.to_owned(),
            address: self.peers.web_peer_v4.to_string(),
            port: self.peers.web_incus_port,
        })
    }
}

/// The exposed services of the releases that a worker retains.
#[derive(Debug, Default)]
pub struct WorkerServices {
    pub live: Vec<ExposedService>,
    /// Those that a rollback brings back. None when the worker's agent does not tell, which is not the same as a release without any.
    pub old: Option<Vec<ExposedService>>,
}

/// Every host port that a release of Instance `id` can expose a service on.
#[must_use]
pub fn possible_ports(id: i64) -> Vec<u16> {
    let slots = [ServiceSlot::Primary, ServiceSlot::Secondary];
    let ports = slots.map(|slot| [ssr_host_port(id, slot), nightwatch_host_port(id, slot)]);
    ports.concat()
}

/// Reads the active `exposed_services` recorded on `worker_node` for split Instance `instance_id`
/// ([`read_worker_services`]).
pub async fn read_worker_exposed_services(
    state: &AppState,
    instance_id: i64,
    worker_node: &str,
    step: Option<&str>,
) -> Result<Vec<ExposedService>, JobError> {
    let services = read_worker_services(state, instance_id, worker_node, step).await?;
    Ok(services.live)
}

/// Reads what the releases of split Instance `instance_id` on `worker_node` expose via `instance.release_read` (`role: "worker"`).
pub async fn read_worker_services(
    state: &AppState,
    instance_id: i64,
    worker_node: &str,
    step: Option<&str>,
) -> Result<WorkerServices, JobError> {
    let params = json!({
        "instance_id": instance_id,
        "role": ReleaseRole::Worker,
    });
    let out = match step {
        Some(step) => {
            send_step(
                state,
                worker_node,
                action::INSTANCE_RELEASE_READ,
                step,
                params,
            )
            .await?
        }
        None => send_action(state, worker_node, action::INSTANCE_RELEASE_READ, params).await?,
    };
    let read = |field: &str| {
        let Some(raw) = out.get(field).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        serde_json::from_value(raw.clone()).map(Some).map_err(|e| {
            JobError::coded(
                "deployment.selection_invalid",
                format_args!("invalid worker {field} readback: {e}"),
            )
        })
    };
    Ok(WorkerServices {
        live: read("exposed_services")?.unwrap_or_default(),
        old: read("old_exposed_services")?,
    })
}

/// Resolves the container-side local port for Inertia SSR:
/// 1. Port parsed from `INERTIA_SSR_URL` in `environment` (e.g. `http://127.0.0.1:13920` -> `13920`)
/// 2. `--port=N` or `--port N` in the SSR command tokens
/// 3. Default [`DEFAULT_SSR_PORT`] (`13714`).
#[must_use]
pub fn resolve_ssr_port(environment: &Map<String, Value>, command_tokens: &[String]) -> u16 {
    if let Some(url) = environment.get("INERTIA_SSR_URL").and_then(Value::as_str)
        && let Some(port) = parse_host_port(url)
    {
        return port;
    }
    if let Some(port) = parse_cli_port_flag(command_tokens) {
        return port;
    }
    DEFAULT_SSR_PORT
}

/// Resolves the container-side local port for Laravel Nightwatch:
/// 1. `:port` parsed from `NIGHTWATCH_INGEST_URI` in `environment`
/// 2. Default [`DEFAULT_NIGHTWATCH_PORT`] (`2407`).
#[must_use]
pub fn resolve_nightwatch_port(environment: &Map<String, Value>) -> u16 {
    if let Some(uri) = environment
        .get("NIGHTWATCH_INGEST_URI")
        .and_then(Value::as_str)
        && let Some(port) = parse_host_port(uri)
    {
        return port;
    }
    DEFAULT_NIGHTWATCH_PORT
}

fn is_ssr_process(name: &str, tokens: &[String]) -> bool {
    if name.eq_ignore_ascii_case("ssr") {
        return true;
    }
    tokens.iter().any(|token| {
        token.contains("inertia:start-ssr") || token.contains("ssr.mjs") || token.contains("ssr.js")
    })
}

fn is_nightwatch_process(name: &str, tokens: &[String]) -> bool {
    if name.eq_ignore_ascii_case("nightwatch") {
        return true;
    }
    tokens
        .iter()
        .any(|token| token.contains("nightwatch:agent"))
}

fn command_tokens(command: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    match command {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    if s.contains(char::is_whitespace) {
                        out.extend(s.split_whitespace().map(str::to_owned));
                    } else {
                        out.push(s.to_owned());
                    }
                }
            }
        }
        Some(Value::String(s)) => {
            out.extend(s.split_whitespace().map(str::to_owned));
        }
        _ => {}
    }
    out
}

/// Parses an explicit non-zero port from a URL (`http://127.0.0.1:13920/render`) or `host:port`
/// authority (`127.0.0.1:2407`, `[::1]:13920`).
fn parse_host_port(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let authority = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    let port_str = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split_once("]:").map(|(_, p)| p)?
    } else {
        let (_, port_part) = host_port.rsplit_once(':')?;
        port_part
    };
    let port: u16 = port_str.parse().ok()?;
    (port > 0).then_some(port)
}

fn parse_cli_port_flag(tokens: &[String]) -> Option<u16> {
    let mut iter = tokens.iter();
    while let Some(token) = iter.next() {
        if let Some(rest) = token.strip_prefix("--port=") {
            if let Ok(port) = rest.trim_matches(['"', '\'']).parse::<u16>()
                && port > 0
            {
                return Some(port);
            }
        } else if token == "--port"
            && let Some(next) = iter.next()
            && let Ok(port) = next.trim_matches(['"', '\'']).parse::<u16>()
            && port > 0
        {
            return Some(port);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    fn process(id: i64, name: &str, command: Value, desired_state: &str) -> Process {
        let mut spec = Map::new();
        spec.insert("command".into(), command);
        Process {
            id,
            node: "worker-1".into(),
            instance_id: Some(42),
            project_process_id: None,
            project_copy: true,
            name: name.into(),
            runtime: "systemd".into(),
            spec,
            desired_state: desired_state.into(),
            status: "active".into(),
            runtime_status: Some("active".into()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn resolves_ssr_port_from_env_flag_or_default() {
        let mut env = Map::new();
        env.insert("INERTIA_SSR_URL".into(), json!("http://127.0.0.1:13920"));
        let tokens = command_tokens(Some(&json!([
            "php",
            "artisan",
            "inertia:start-ssr",
            "--port=13800"
        ])));
        // Env wins over CLI flag.
        assert_eq!(resolve_ssr_port(&env, &tokens), 13_920);

        // Env with path suffix still parses.
        env.insert(
            "INERTIA_SSR_URL".into(),
            json!("http://localhost:13921/render"),
        );
        assert_eq!(resolve_ssr_port(&env, &tokens), 13_921);

        // Without env, `--port=13800` wins.
        assert_eq!(resolve_ssr_port(&Map::new(), &tokens), 13_800);

        // Space-separated `--port 13801` works.
        let spaced = command_tokens(Some(&json!([
            "node",
            "bootstrap/ssr/ssr.mjs",
            "--port",
            "13801"
        ])));
        assert_eq!(resolve_ssr_port(&Map::new(), &spaced), 13_801);

        // Default fallback when neither env nor CLI specifies a port.
        let plain = command_tokens(Some(&json!(["bun", "bootstrap/ssr/ssr.js"])));
        assert_eq!(resolve_ssr_port(&Map::new(), &plain), DEFAULT_SSR_PORT);
    }

    #[test]
    fn resolves_nightwatch_port_from_env_or_default() {
        let mut env = Map::new();
        env.insert("NIGHTWATCH_INGEST_URI".into(), json!("127.0.0.1:2509"));
        assert_eq!(resolve_nightwatch_port(&env), 2_509);
        assert_eq!(
            resolve_nightwatch_port(&Map::new()),
            DEFAULT_NIGHTWATCH_PORT
        );
    }

    #[test]
    fn two_slot_host_ports_stay_in_bounds_and_alternate_cleanly() {
        let id = 42;
        assert_eq!(ssr_host_port(id, ServiceSlot::Primary), 20_084);
        assert_eq!(ssr_host_port(id, ServiceSlot::Secondary), 20_085);
        assert_eq!(nightwatch_host_port(id, ServiceSlot::Primary), 24_084);
        assert_eq!(nightwatch_host_port(id, ServiceSlot::Secondary), 24_085);

        // Boundary check: max bucket 1999 stays inside documented ranges.
        assert_eq!(ssr_host_port(1999, ServiceSlot::Secondary), 23_999);
        assert_eq!(nightwatch_host_port(1999, ServiceSlot::Secondary), 27_999);

        let worker_ip = Ipv4Addr::new(10, 44, 0, 10);
        let web_ip = Ipv4Addr::new(10, 44, 0, 12);
        let procs = vec![process(
            7,
            "ssr",
            json!(["php", "artisan", "inertia:start-ssr"]),
            PROCESS_RUNNING,
        )];

        // First deploy selects Primary.
        let slot1 = next_slot(id, &[]);
        assert_eq!(slot1, ServiceSlot::Primary);
        let live1 = plan_exposed_services(
            id,
            "orbit",
            &procs,
            &Map::new(),
            worker_ip,
            Some(web_ip),
            slot1,
        );

        // Second deploy alternates to Secondary so candidate never collides with live1.
        let slot2 = next_slot(id, &live1);
        assert_eq!(slot2, ServiceSlot::Secondary);
        let live2 = plan_exposed_services(
            id,
            "orbit",
            &procs,
            &Map::new(),
            worker_ip,
            Some(web_ip),
            slot2,
        );
        assert_ne!(live1[0].host_port, live2[0].host_port);

        // Third deploy alternates back to Primary.
        assert_eq!(next_slot(id, &live2), ServiceSlot::Primary);
    }

    #[test]
    fn detects_ssr_and_nightwatch_and_builds_web_env_and_access() {
        let worker_ip = Ipv4Addr::new(10, 44, 0, 10);
        let web_ip = Ipv4Addr::new(10, 44, 0, 12);
        let procs = vec![
            process(
                10,
                "horizon",
                json!(["php", "artisan", "horizon"]),
                PROCESS_RUNNING,
            ),
            process(
                11,
                "inertia-renderer",
                json!(["bun", "bootstrap/ssr/ssr.mjs"]),
                PROCESS_RUNNING,
            ),
            process(
                12,
                "telemetry",
                json!(["php", "artisan", "nightwatch:agent"]),
                PROCESS_RUNNING,
            ),
            process(
                13,
                "ssr",
                json!(["php", "artisan", "inertia:start-ssr"]),
                "stopped",
            ),
        ];

        let mut base_env = Map::new();
        base_env.insert("APP_ENV".into(), json!("production"));
        base_env.insert("INERTIA_SSR_URL".into(), json!("http://127.0.0.1:13920"));

        let services = plan_exposed_services(
            42,
            "orbit",
            &procs,
            &base_env,
            worker_ip,
            Some(web_ip),
            ServiceSlot::Primary,
        );
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].kind, ExposedServiceKind::Ssr);
        assert_eq!(
            services[0].unit_name,
            "orbit-process-11-inertia-renderer.service"
        );
        assert_eq!(services[0].container_port, 13_920);
        assert_eq!(services[0].host_port, 20_084);
        assert_eq!(services[0].listen_ip, worker_ip);
        assert_eq!(services[0].web_peer_ip, Some(web_ip));

        assert_eq!(services[1].kind, ExposedServiceKind::Nightwatch);
        assert_eq!(services[1].unit_name, "orbit-process-12-telemetry.service");
        assert_eq!(services[1].container_port, 2_407);
        assert_eq!(services[1].host_port, 24_084);

        let web_env = web_environment(&base_env, 42, "orbit", worker_ip, &services);
        assert_eq!(
            web_env.get("INERTIA_SSR_URL"),
            Some(&json!("http://worker-42.orbit:20084"))
        );
        assert_eq!(
            web_env.get("INERTIA_SSR_ENSURE_BUNDLE_EXISTS"),
            Some(&json!("false"))
        );
        assert_eq!(web_env.get("INERTIA_SSR_TIMEOUT"), Some(&json!("2")));
        assert_eq!(
            web_env.get("NIGHTWATCH_INGEST_URI"),
            Some(&json!("10.44.0.10:24084"))
        );
        // Original worker env stays untouched.
        assert_eq!(
            base_env.get("INERTIA_SSR_URL"),
            Some(&json!("http://127.0.0.1:13920"))
        );

        // Existing INERTIA_SSR_TIMEOUT in base_env is preserved.
        let mut custom_timeout_env = base_env.clone();
        custom_timeout_env.insert("INERTIA_SSR_TIMEOUT".into(), json!("5"));
        let web_env_custom =
            web_environment(&custom_timeout_env, 42, "orbit", worker_ip, &services);
        assert_eq!(web_env_custom.get("INERTIA_SSR_TIMEOUT"), Some(&json!("5")));

        // Access merges worker-<id>.<suffix> host + both ACL endpoints without losing existing ones.
        let base_access = json!({
            "endpoints": [{"address": "10.0.0.5", "port": 5432}],
            "hosts": [{"address": "10.0.0.6", "name": "reverb.orbit"}]
        });
        let merged = merge_web_access(base_access, 42, "orbit", worker_ip, &services);
        assert_eq!(
            merged["endpoints"],
            json!([
                {"address": "10.0.0.5", "port": 5432},
                {"address": "10.44.0.10", "port": 20084},
                {"address": "10.44.0.10", "port": 24084}
            ])
        );
        assert_eq!(
            merged["hosts"],
            json!([
                {"address": "10.0.0.6", "name": "reverb.orbit"},
                {"address": "10.44.0.10", "name": "worker-42.orbit"}
            ])
        );
    }

    #[test]
    fn nightwatch_only_does_not_add_worker_hosts_entry() {
        let worker_ip = Ipv4Addr::new(10, 44, 0, 10);
        let procs = vec![process(
            12,
            "nightwatch",
            json!(["php", "artisan", "nightwatch:agent"]),
            PROCESS_RUNNING,
        )];
        let services = plan_exposed_services(
            7,
            "orbit",
            &procs,
            &Map::new(),
            worker_ip,
            None,
            ServiceSlot::Primary,
        );
        assert_eq!(services.len(), 1);
        let merged = merge_web_access(
            json!({"endpoints": [], "hosts": []}),
            7,
            "orbit",
            worker_ip,
            &services,
        );
        assert_eq!(
            merged["endpoints"],
            json!([{"address": "10.44.0.10", "port": 24014}])
        );
        assert_eq!(merged["hosts"], json!([]));
    }

    #[test]
    fn incus_peer_port_avoids_coexistence_caddy_ports() {
        assert_eq!(
            incus_peer_port(&orbit_proto::RoleSettings::default()),
            DEFAULT_INCUS_PEER_PORT
        );
        assert_eq!(
            incus_peer_port(&orbit_proto::RoleSettings {
                caddy_https_port: Some(8444),
                ..Default::default()
            }),
            8445
        );
        assert_eq!(
            incus_peer_port(&orbit_proto::RoleSettings {
                caddy_http_port: Some(8445),
                caddy_https_port: Some(8444),
                ..Default::default()
            }),
            8446
        );
    }
}
