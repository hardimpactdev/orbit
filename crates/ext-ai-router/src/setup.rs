//! The collector's setup: `ai-router:setup` and `ai-router:destroy`, and the stored setup the reads and the forwarder
//! build on.
//!
//! Setup checks the target node and the Valkey connection, records the setup with its secrets, then makes three core
//! records through the families' own requests and waits for each Operation:
//!
//! 1. a firewall rule on the Valkey server's node that lets the collector node reach Valkey (none when the collector
//!    runs on that node);
//! 2. the node Process `ai-router-collector`, whose root-only environment file holds the keys and tokens;
//! 3. the Route `collector.ai-router.<suffix>` on the collector node, a proxy to the collector on `127.0.0.1:8787`.
//!
//! Setup can run again with the same input: it keeps the tokens and every record that is current, replaces one that
//! failed or whose configuration changed, and finishes what an earlier run left. Destroy removes the Process, the Route
//! and the firewall rule, then deletes the setup and its secrets. Valkey's data and the cache connection stay.
//!
//! Ported from Orbit's `EnableAiRouterAction`, `DisableAiRouterAction`, `AiRouterPlacement`, `AiRouterState`,
//! `AiRouterProcess`, `AiRouterCollectorEnvironment` and `AiRouterLifecycleLock`.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use orbit_extension::{Host, HostResult, NodeFacts, OperationFacts, Refusal, Secret};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{reader, store};

/// The collector Process's name on its node.
pub const PROCESS_NAME: &str = "ai-router-collector";

/// The loopback port the collector listens on.
pub const COLLECTOR_PORT: u16 = 8787;

/// The collector program on the node.
pub const COLLECTOR_EXECUTABLE: &str = "/usr/local/bin/orbit-ai-router-collector";

/// The firewall rule's label.
pub const FIREWALL_LABEL: &str = "ai-router collector";

/// The collector's hostname under the Gateway's domain suffix: `collector.ai-router.orbit` for `orbit`.
pub fn hostname(suffix: &str) -> String {
    format!("collector.ai-router.{suffix}")
}

/// The stored setup: what `ai-router:setup` recorded and the core records it made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setup {
    /// The node that runs the collector.
    pub node: String,
    /// The slug of the Valkey database connection the collector writes to.
    pub cache_connection: String,
    /// CLIProxyAPI's Management API origin as the collector reaches it, such as `http://127.0.0.1:8317`.
    pub router_url: String,
    /// The collector's hostname.
    pub hostname: String,
    /// The collector Process.
    pub process_id: Option<i64>,
    /// The collector Route.
    pub route_id: Option<i64>,
    /// The node of the collector's firewall rule.
    pub firewall_node: Option<String>,
    /// The collector's firewall rule, when one was needed.
    pub firewall_rule_id: Option<i64>,
    management_key: Secret,
    client_key: Option<Secret>,
    read_token: Secret,
    control_token: Secret,
}

impl Setup {
    fn from_row(row: store::Row, suffix: &str) -> Self {
        Self {
            node: row.node,
            cache_connection: row.cache_connection,
            router_url: row.router_url,
            hostname: hostname(suffix),
            process_id: row.process_id,
            route_id: row.route_id,
            firewall_node: row.firewall_node,
            firewall_rule_id: row.firewall_rule_id,
            management_key: row.management_key,
            client_key: row.client_key,
            read_token: row.read_token,
            control_token: row.control_token,
        }
    }

    /// CLIProxyAPI's management key.
    pub fn management_key(&self) -> &Secret {
        &self.management_key
    }

    /// The direct-client key, an entry of CLIProxyAPI's `api-keys`, when setup was given one.
    pub fn client_key(&self) -> Option<&Secret> {
        self.client_key.as_ref()
    }

    /// The collector's read token: `Authorization: Bearer` for its snapshot reads.
    pub fn read_token(&self) -> &Secret {
        &self.read_token
    }

    /// The collector's control token: `Authorization: Bearer` for its account switches
    /// (`PATCH /v1/accounts/{account}` with `{"disabled": bool}`).
    pub fn control_token(&self) -> &Secret {
        &self.control_token
    }

    /// Whether setup finished: the collector Process and Route are recorded.
    pub fn complete(&self) -> bool {
        self.process_id.is_some() && self.route_id.is_some()
    }

    /// The router's origin as nodes and the Gateway reach it: the scheme, host and port of the recorded URL, with no
    /// path. A loopback host becomes the collector node's private address.
    ///
    /// # Errors
    ///
    /// 409 `ai_router.node_invalid` when the URL is loopback and the collector node has no private address.
    pub async fn reachable_origin(&self, host: &dyn Host) -> HostResult<String> {
        reachable_origin(&self.router_url, host.node(&self.node).await?.as_ref())
    }
}

fn reachable_origin(router_url: &str, node: Option<&NodeFacts>) -> HostResult<String> {
    let invalid = || {
        Refusal::conflict(
            "ai_router.disabled",
            "Set up the ai-router extension with ai-router:setup first.",
        )
    };
    let url = reqwest::Url::parse(router_url).map_err(|_| invalid())?;
    let mut host = match url.host() {
        Some(url::Host::Ipv6(a)) => format!("[{a}]"),
        Some(h) => h.to_string(),
        None => return Err(invalid()),
    };
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        None => false,
    };
    if loopback {
        host = node
            .and_then(|n| n.private_address.clone())
            .ok_or_else(|| {
                Refusal::conflict(
                    "ai_router.node_invalid",
                    "The router node has no private address to reach its local router URL.",
                )
            })?;
    }
    Ok(match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    })
}

/// The stored setup, when there is one.
///
/// # Errors
///
/// The store's failure as a 500 refusal.
pub async fn current(host: &dyn Host) -> HostResult<Option<Setup>> {
    Ok(store::get()
        .await
        .map_err(internal)?
        .map(|row| Setup::from_row(row, &host.domain_suffix())))
}

/// The stored setup.
///
/// # Errors
///
/// 409 `ai_router.disabled` while the collector is not set up, or the store's failure.
pub async fn require(host: &dyn Host) -> HostResult<Setup> {
    current(host).await?.ok_or_else(|| {
        Refusal::conflict(
            "ai_router.disabled",
            "Set up the ai-router extension with ai-router:setup first.",
        )
    })
}

/// What `ai-router:setup`, `ai-router:destroy` and `ai-router:status` show. It never holds a key or a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Whether the collector is set up: its Process and Route are recorded.
    pub enabled: bool,
    /// The collector's hostname.
    pub hostname: String,
    /// The collector node.
    pub node: Option<String>,
    /// The Valkey connection's slug.
    pub cache_connection: Option<String>,
    /// When the collector last wrote the snapshot; null until it has, or while Valkey cannot be read.
    pub collected_at: Option<String>,
    /// The collector Process.
    pub process_id: Option<i64>,
    /// The collector Route.
    pub route_id: Option<i64>,
    /// The collector's firewall rule.
    pub firewall_rule_id: Option<i64>,
}

impl Status {
    /// The status as the API shows it.
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "hostname": self.hostname,
            "node": self.node,
            "cache_connection": self.cache_connection,
            "collected_at": self.collected_at,
            "process_id": self.process_id,
            "route_id": self.route_id,
            "firewall_rule_id": self.firewall_rule_id,
        })
    }

    fn disabled(host: &dyn Host) -> Self {
        Self {
            enabled: false,
            hostname: hostname(&host.domain_suffix()),
            node: None,
            cache_connection: None,
            collected_at: None,
            process_id: None,
            route_id: None,
            firewall_rule_id: None,
        }
    }
}

/// The collector's state. A snapshot that cannot be read answers `collected_at: null`, so a status still reads.
///
/// # Errors
///
/// The store's failure.
pub async fn status(host: &dyn Host) -> HostResult<Status> {
    let Some(setup) = current(host).await? else {
        return Ok(Status::disabled(host));
    };
    let collected_at = match reader::read(host, &setup).await {
        Ok(snapshot) => snapshot.and_then(|s| s.collected_at().map(str::to_owned)),
        Err(err) => {
            tracing::warn!(code = err.code, "ai-router status read no snapshot");
            None
        }
    };
    Ok(Status {
        enabled: setup.complete(),
        hostname: setup.hostname,
        node: Some(setup.node),
        cache_connection: Some(setup.cache_connection),
        collected_at,
        process_id: setup.process_id,
        route_id: setup.route_id,
        firewall_rule_id: setup.firewall_rule_id,
    })
}

fn internal(err: laravel::Error) -> Refusal {
    tracing::error!(%err, "ai-router store");
    Refusal::new(
        500,
        "internal",
        "The ai-router setup could not be read or written.",
    )
}

fn invalid(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation_failed", message)
}

// ---- input ----

/// A checked `ai-router:setup` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Input {
    pub node: String,
    pub cache_connection: String,
    pub router_url: String,
    pub management_key: Secret,
    pub client_key: Option<Secret>,
}

const FIELDS: [&str; 5] = [
    "node",
    "cache_connection",
    "cliproxy_url",
    "cliproxy_management_key",
    "cliproxy_client_key",
];

/// Checks the body: `node`, `cache_connection`, `cliproxy_url` (an http or https origin), `cliproxy_management_key`
/// and the optional `cliproxy_client_key`, as Orbit's `EnableAiRouterRequest`.
pub(crate) fn input(body: &Value) -> HostResult<Input> {
    let Some(body) = body.as_object() else {
        return Err(invalid("body: must be a JSON object"));
    };
    if let Some(key) = body.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(invalid(format!(
            "{key}: unknown field; fields are {}",
            FIELDS.join(", ")
        )));
    }
    let mut errors = Vec::new();
    let mut text = |key: &str, max: usize| -> Option<String> {
        match body.get(key) {
            Some(Value::String(s))
                if !s.is_empty() && s.chars().count() <= max && !s.contains(['\n', '\r', '\0']) =>
            {
                Some(s.clone())
            }
            None | Some(Value::Null) => {
                errors.push(format!("{key}: is required"));
                None
            }
            Some(_) => {
                errors.push(format!(
                    "{key}: must be a string of 1 to {max} characters without line breaks"
                ));
                None
            }
        }
    };
    let node = text("node", 63);
    let cache_connection = text("cache_connection", 64);
    let router_url = text("cliproxy_url", 512);
    let management_key = text("cliproxy_management_key", 512);
    let client_key = match body.get("cliproxy_client_key") {
        None | Some(Value::Null) => None,
        Some(_) => text("cliproxy_client_key", 512),
    };
    let router_url = router_url.and_then(|u| match router_origin(&u) {
        Some(origin) => Some(origin),
        None => {
            errors.push(
                "cliproxy_url: must be an http or https URL with a host, without credentials, query or fragment"
                    .into(),
            );
            None
        }
    });
    if !errors.is_empty() {
        return Err(invalid(errors.join("; ")));
    }
    Ok(Input {
        node: node.expect("checked"),
        cache_connection: cache_connection.expect("checked"),
        router_url: router_url.expect("checked"),
        management_key: Secret::new(management_key.expect("checked")),
        client_key: client_key.map(Secret::new),
    })
}

/// The URL without a trailing `/`, when it is one the collector accepts (`Management::new`).
fn router_origin(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let ok = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    ok.then(|| raw.trim_end_matches('/').to_owned())
}

// ---- setup ----

/// One setup or destroy at a time, as Orbit's lifecycle lock: a run waits for the one before it, up to
/// [`Timing::lock`].
static LIFECYCLE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How long a run waits: for the run before it, and for each core Operation it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    /// The wait for another setup or destroy to end, as Orbit's lock blocks for 60 seconds.
    pub lock: Duration,
    /// The wait for each Operation before the run answers `*_pending`.
    pub each: Duration,
}

impl Timing {
    pub(crate) const DEFAULT: Self = Self {
        lock: Duration::from_secs(60),
        each: Duration::from_secs(120),
    };

    async fn lock(&self) -> HostResult<tokio::sync::MutexGuard<'static, ()>> {
        tokio::time::timeout(self.lock, LIFECYCLE.lock())
            .await
            .map_err(|_| {
                Refusal::conflict(
                    "operation.target_busy",
                    "Another ai-router setup or destroy is running; retry after it ends.",
                )
            })
    }
}

struct Waits {
    each: Duration,
}

impl Waits {
    /// Follows an Operation until it ends or the wait is over. A failed or cancelled Operation answers `failed` (with
    /// `status`); one still running answers `pending` (409). Both name it in `details.operation_id`.
    async fn finish(
        &self,
        host: &dyn Host,
        mut op: OperationFacts,
        failed: (u16, &'static str),
        pending: &'static str,
    ) -> HostResult<OperationFacts> {
        let started = Instant::now();
        loop {
            if op.finished() {
                if op.succeeded() {
                    return Ok(op);
                }
                return Err(Refusal::new(
                    failed.0,
                    failed.1,
                    format!("Operation {} ({}) {}.", op.id, op.kind, op.status),
                )
                .with_details(json!({"operation_id": op.id, "error_code": op.error})));
            }
            if started.elapsed() >= self.each {
                return Err(Refusal::conflict(
                    pending,
                    format!(
                        "Operation {} ({}) is still running; follow it, then run setup again.",
                        op.id, op.kind
                    ),
                )
                .with_details(json!({"operation_id": op.id})));
            }
            tokio::time::sleep(self.each.min(Duration::from_millis(100))).await;
            op = host
                .operation(&op.id)
                .await?
                .ok_or_else(|| Refusal::new(500, "internal", "an Operation disappeared"))?;
        }
    }
}

const COLLECTOR_FAILED: (u16, &str) = (502, "ai_router.collector_failed");
const COLLECTOR_PENDING: &str = "ai_router.collector_pending";
const PUBLICATION_FAILED: (u16, &str) = (422, "ai_router.caddy_publication_failed");
const PUBLICATION_PENDING: &str = "ai_router.caddy_publication_pending";
const FIREWALL_FAILED: (u16, &str) = (502, "ai_router.firewall_failed");
const FIREWALL_PENDING: &str = "ai_router.firewall_pending";

/// The target node: active, Linux, online and with a private address (`ai_router.node_invalid`).
async fn target_node(host: &dyn Host, name: &str) -> HostResult<NodeFacts> {
    match host.node(name).await? {
        Some(n) if n.platform == "linux" && n.online && n.private_address.is_some() => Ok(n),
        _ => Err(Refusal::new(
            422,
            "ai_router.node_invalid",
            format!(
                "ai-router setup requires an online Linux node with a private address; {name} is not one."
            ),
        )),
    }
}

/// The Valkey connection: a `redis` connection on a node with the active database role, running
/// (`ai_router.cache_missing`, `ai_router.cache_invalid`, `ai_router.cache_unplaced`).
async fn cache(host: &dyn Host, slug: &str) -> HostResult<orbit_extension::DatabaseConnection> {
    let Some(c) = host.database_connection(slug).await? else {
        return Err(Refusal::new(
            422,
            "ai_router.cache_missing",
            "ai-router setup requires a registered Redis database connection for shared Valkey.",
        ));
    };
    if c.driver != "redis" {
        return Err(Refusal::new(
            422,
            "ai_router.cache_invalid",
            "The ai-router cache connection must use the redis driver.",
        ));
    }
    let placed = host
        .node(&c.node)
        .await?
        .is_some_and(|n| n.has_role("database"));
    if !placed {
        return Err(Refusal::new(
            422,
            "ai_router.cache_unplaced",
            "Shared Valkey must run on a node with the active database role.",
        ));
    }
    if c.status != "active" || c.host.is_none() || c.port == 0 {
        return Err(Refusal::new(
            422,
            "ai_router.cache_unplaced",
            format!(
                "The cache connection {slug} is {}, not running yet.",
                c.status
            ),
        ));
    }
    Ok(c)
}

fn token() -> String {
    use std::fmt::Write as _;
    rand::random::<[u8; 24]>()
        .iter()
        .fold(String::with_capacity(48), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// The collector's environment. The Process keeps it encrypted and writes it to a root-only file on the node.
fn environment(
    row: &store::Row,
    cache: &orbit_extension::DatabaseConnection,
) -> BTreeMap<&'static str, String> {
    BTreeMap::from([
        ("AI_ROUTER_PORT", COLLECTOR_PORT.to_string()),
        (
            "AI_ROUTER_CACHE_HOST",
            cache.host.clone().unwrap_or_default(),
        ),
        ("AI_ROUTER_CACHE_PORT", cache.port.to_string()),
        ("AI_ROUTER_CACHE_USERNAME", cache.username.clone()),
        (
            "AI_ROUTER_CACHE_PASSWORD",
            cache.password.expose().to_owned(),
        ),
        ("AI_ROUTER_CLIPROXY_URL", row.router_url.clone()),
        (
            "AI_ROUTER_MANAGEMENT_KEY",
            row.management_key.expose().to_owned(),
        ),
        ("AI_ROUTER_READ_TOKEN", row.read_token.expose().to_owned()),
        (
            "AI_ROUTER_CONTROL_TOKEN",
            row.control_token.expose().to_owned(),
        ),
    ])
}

/// A digest of the environment, so a setup again replaces the Process only when its configuration changed.
fn digest(environment: &BTreeMap<&'static str, String>) -> String {
    let mut hash = Sha256::new();
    for (k, v) in environment {
        hash.update(k.as_bytes());
        hash.update([0]);
        hash.update(v.as_bytes());
        hash.update([0]);
    }
    hash.finalize()
        .iter()
        .fold(String::with_capacity(64), |mut s, b| {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
            s
        })
}

async fn save(row: &store::Row) -> HostResult<()> {
    store::save(row).await.map_err(internal)
}

/// `ai-router:setup`.
pub(crate) async fn run_setup(host: &dyn Host, input: Input, timing: Timing) -> HostResult<Status> {
    let _lock = timing.lock().await?;
    let waits = Waits { each: timing.each };
    let node = target_node(host, &input.node).await?;
    let cache = cache(host, &input.cache_connection).await?;
    let previous = store::get().await.map_err(internal)?;
    if let Some(p) = &previous
        && p.node != input.node
    {
        return Err(Refusal::conflict(
            "ai_router.node_changed",
            format!(
                "The collector runs on {}; run ai-router:destroy before setting it up on {}.",
                p.node, input.node
            ),
        ));
    }
    let hostname = hostname(&host.domain_suffix());
    let owned_route = previous.as_ref().and_then(|p| p.route_id);
    if let Some(route) = host.route(&hostname).await?
        && Some(route.id) != owned_route
    {
        return Err(Refusal::conflict(
            "ai_router.hostname_taken",
            format!("Route {} already serves {hostname}.", route.id),
        ));
    }
    let owned_process = previous.as_ref().and_then(|p| p.process_id);
    if let Some(p) = host.process(&node.name, PROCESS_NAME).await?
        && Some(p.id) != owned_process
    {
        return Err(Refusal::conflict(
            "ai_router.process_taken",
            format!(
                "Process {} on {} already uses the name {PROCESS_NAME}.",
                p.id, node.name
            ),
        ));
    }
    let mut row = match previous {
        Some(p) => store::Row {
            node: input.node,
            cache_connection: input.cache_connection,
            router_url: input.router_url,
            management_key: input.management_key,
            client_key: input.client_key.or(p.client_key),
            ..p
        },
        None => store::Row {
            node: input.node,
            cache_connection: input.cache_connection,
            router_url: input.router_url,
            management_key: input.management_key,
            client_key: input.client_key,
            read_token: Secret::new(token()),
            control_token: Secret::new(token()),
            environment_digest: None,
            process_id: None,
            route_id: None,
            firewall_node: None,
            firewall_rule_id: None,
        },
    };
    save(&row).await?;

    firewall(host, &waits, &mut row, &node, &cache).await?;
    process(host, &waits, &mut row, &cache).await?;
    route(host, &waits, &mut row, &hostname).await?;
    status(host).await
}

/// The rule that lets the collector node reach Valkey, on Valkey's node. None when the collector runs there.
async fn firewall(
    host: &dyn Host,
    waits: &Waits,
    row: &mut store::Row,
    node: &NodeFacts,
    cache: &orbit_extension::DatabaseConnection,
) -> HostResult<()> {
    let wanted = (cache.node != node.name).then(|| {
        (
            cache.node.clone(),
            cache.port.to_string(),
            node.private_address.clone().unwrap_or_default(),
        )
    });
    if let (Some(rule_node), Some(id)) = (row.firewall_node.clone(), row.firewall_rule_id) {
        let current = host.firewall_rule(&rule_node, id).await?;
        let matches = current.as_ref().is_some_and(|r| {
            r.status == "active"
                && wanted.as_ref().is_some_and(|(n, port, source)| {
                    r.node == *n && r.port == *port && r.source == *source && r.protocol == "tcp"
                })
        });
        if matches {
            return Ok(());
        }
        if current.is_some() {
            let op = host.firewall_rule_destroy(&rule_node, id).await?;
            waits
                .finish(host, op, FIREWALL_FAILED, FIREWALL_PENDING)
                .await?;
        }
        row.firewall_node = None;
        row.firewall_rule_id = None;
        save(row).await?;
    }
    let Some((rule_node, port, source)) = wanted else {
        return Ok(());
    };
    let op = host
        .firewall_rule_create(
            &rule_node,
            json!({"action": "allow", "port": port, "protocol": "tcp", "source": source, "label": FIREWALL_LABEL}),
        )
        .await?;
    // An allow that Orbit's own access already gives records no rule.
    row.firewall_node = Some(rule_node);
    row.firewall_rule_id = op.input["rule_id"].as_i64();
    save(row).await?;
    waits
        .finish(host, op, FIREWALL_FAILED, FIREWALL_PENDING)
        .await?;
    Ok(())
}

/// The collector Process. A current one stays without a restart; one that failed or whose environment changed is
/// replaced.
async fn process(
    host: &dyn Host,
    waits: &Waits,
    row: &mut store::Row,
    cache: &orbit_extension::DatabaseConnection,
) -> HostResult<()> {
    let environment = environment(row, cache);
    let digest = digest(&environment);
    if let Some(p) = host.process(&row.node, PROCESS_NAME).await? {
        if p.status == "active" && row.environment_digest.as_deref() == Some(digest.as_str()) {
            return Ok(());
        }
        if p.status == "creating" {
            return Err(Refusal::conflict(
                COLLECTOR_PENDING,
                format!(
                    "The collector Process {} is still being created; follow its Operation, then run setup again.",
                    p.id
                ),
            ));
        }
        let op = host.process_destroy(p.id).await?;
        waits
            .finish(host, op, COLLECTOR_FAILED, COLLECTOR_PENDING)
            .await?;
        row.process_id = None;
        row.environment_digest = None;
        save(row).await?;
    }
    let env: Map<String, Value> = environment
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::String(v)))
        .collect();
    let op = host
        .process_create(json!({
            "target_type": "node",
            "target_id": row.node,
            "name": PROCESS_NAME,
            "runtime": "systemd",
            "command": [COLLECTOR_EXECUTABLE],
            "environment": env,
            "restart_policy": "unless-stopped",
            "start": true,
        }))
        .await?;
    row.process_id = host.process(&row.node, PROCESS_NAME).await?.map(|p| p.id);
    row.environment_digest = Some(digest);
    save(row).await?;
    waits
        .finish(host, op, COLLECTOR_FAILED, COLLECTOR_PENDING)
        .await?;
    Ok(())
}

/// The collector Route: a private proxy on the collector node to the collector's loopback port.
async fn route(
    host: &dyn Host,
    waits: &Waits,
    row: &mut store::Row,
    hostname: &str,
) -> HostResult<()> {
    let upstream = format!("http://127.0.0.1:{COLLECTOR_PORT}");
    if let Some(r) = host.route(hostname).await? {
        let current = r.node == row.node && r.upstream.as_deref() == Some(upstream.as_str());
        if current && r.status == "active" {
            return Ok(());
        }
        if matches!(r.status.as_str(), "pending" | "removing") {
            return Err(Refusal::conflict(
                PUBLICATION_PENDING,
                format!(
                    "Route {} is {}; follow its Operation, then run setup again.",
                    r.id, r.status
                ),
            ));
        }
        let op = host.route_destroy(r.id).await?;
        waits
            .finish(host, op, PUBLICATION_FAILED, PUBLICATION_PENDING)
            .await?;
        row.route_id = None;
        save(row).await?;
    }
    let op = host
        .route_create(json!({"domain": hostname, "node": row.node, "upstream": upstream}))
        .await?;
    row.route_id = op.input["route_id"].as_i64();
    save(row).await?;
    waits
        .finish(host, op, PUBLICATION_FAILED, PUBLICATION_PENDING)
        .await?;
    Ok(())
}

// ---- destroy ----

/// `ai-router:destroy`: refuses while an enabled extension depends on ai-router (`extension.required`), then removes
/// the Process, the Route and the firewall rule and deletes the setup with its secrets. Without a setup it changes
/// nothing.
pub(crate) async fn run_destroy(host: &dyn Host, timing: Timing) -> HostResult<Status> {
    let _lock = timing.lock().await?;
    let waits = Waits { each: timing.each };
    if let Some(dependent) = host.enabled_dependents(crate::SLUG).await?.first() {
        return Err(Refusal::conflict(
            "extension.required",
            format!("The {dependent} extension needs ai-router; disable it first."),
        ));
    }
    let Some(mut row) = store::get().await.map_err(internal)? else {
        return Ok(Status::disabled(host));
    };
    if let Some(p) = host.process(&row.node, PROCESS_NAME).await?
        && Some(p.id) == row.process_id
    {
        let op = host.process_destroy(p.id).await?;
        waits
            .finish(host, op, COLLECTOR_FAILED, COLLECTOR_PENDING)
            .await?;
    }
    row.process_id = None;
    row.environment_digest = None;
    save(&row).await?;
    let hostname = hostname(&host.domain_suffix());
    if let Some(r) = host.route(&hostname).await?
        && Some(r.id) == row.route_id
    {
        let op = host.route_destroy(r.id).await?;
        waits
            .finish(host, op, PUBLICATION_FAILED, PUBLICATION_PENDING)
            .await?;
    }
    row.route_id = None;
    save(&row).await?;
    if let (Some(rule_node), Some(id)) = (row.firewall_node.clone(), row.firewall_rule_id)
        && host.firewall_rule(&rule_node, id).await?.is_some()
    {
        let op = host.firewall_rule_destroy(&rule_node, id).await?;
        waits
            .finish(host, op, FIREWALL_FAILED, FIREWALL_PENDING)
            .await?;
    }
    store::delete().await.map_err(internal)?;
    Ok(Status::disabled(host))
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
