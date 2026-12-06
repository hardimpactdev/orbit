//! `POST /api/v1/nodes/{node}/firewall/migrate` (route `firewall:migrate`, MCP tool `firewall-migrate`): moves one Node from
//! ufw to Orbit's nftables table (docs/reference/firewall-nftables.md#migration).
//!
//! Admission, under the writer and the Node's firewall lock:
//!
//! 1. The shared prelude (crate::firewall::prelude), the Linux check and the executor's report: it must list
//!    `firewall.policy.apply`, `firewall.policy.read` and `firewall.policy.confirm` (409 `firewall.executor_unavailable`).
//! 2. A Node already on `nft` answers a succeeded Operation with `skipped: firewall.backend_nft`.
//! 3. **The complete-diff gate** ([`sort`]): every live ufw rule in the agent's `ufw` fact is sorted into the catalog, a
//!    recorded rule, the executor's floor, retired (covered by a catalog allow), adopted
//!    (an operator rule Orbit can express: it becomes a firewall rule with `origin` `ufw-adopted`), or unsupported. Any
//!    unsupported rule refuses the migration with 409 `firewall.migration_unsupported_rule` and records nothing; ufw stays.
//! 4. The adopted rules are recorded `active`; the shadow and the enforcing policy are computed (two generations).
//!
//! The run's steps, each after the one before:
//!
//! | Step | Action | What it does |
//! | --- | --- | --- |
//! | `docker-forward` | `json.ensure` | Only with Docker: `ip-forward-no-drop` in `/etc/docker/daemon.json`, so a Docker restart never drops forwarded traffic again |
//! | `boot-unit`, `boot-enable` | `file.ensure`, `systemd.unit.ensure` | `orbit-firewall.service`: loads the applied table at boot, after `nftables.service` and before the network |
//! | `shadow` | `firewall.policy.apply` | The policy in shadow mode: it records what it would drop and drops nothing |
//! | `soak` | `firewall.policy.read` | After `soak_seconds`: the would-drop record |
//! | `enforce` | `firewall.policy.apply` | Only when the soak saw no would-drop: the enforcing policy, pending for 60 s |
//! | `confirm` | `firewall.policy.confirm` | Only after the Gateway opened a new TCP connection to SSH over `WireGuard`; else the executor restores the shadow policy |
//! | `ufw-off` | `systemd.unit.ensure` | `ufw.service` stopped (ufw flushes its chains) and disabled |
//! | `flag` | `file.ensure` | `/etc/orbit/firewall-backend` reads `nft`: ufw and its writers are refused from here on |
//!
//! ufw is off before the flag is written. On success the Node's backend is `nft`.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use laravel::axum::extract::{ConnectInfo, Path, Request};
use laravel::axum::http::StatusCode;
use laravel::axum::response::Response;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};
use crate::engine::{self, StepRow, WRITER};
use crate::firewall::{self, Admission, Created, Kind};
use crate::firewall_desired::{self, DesiredError, DesiredRule};
use crate::firewall_policy::{self, Computed, Mode};
use crate::route_engine::Outputs;

#[derive(laravel::db::FromRow)]
struct Text {
    value: Option<String>,
}

pub(crate) const KIND: &str = "firewall.migrate";
/// The boot unit's name and path.
const UNIT: &str = "orbit-firewall.service";
const UNIT_PATH: &str = "/etc/systemd/system/orbit-firewall.service";
/// The Node's backend flag (docs/reference/executor.md#the-nftables-policy).
const FLAG_PATH: &str = "/etc/orbit/firewall-backend";
/// The `WireGuard` port the boot unit names for a Node that never applied a policy; the kernel's joins it.
const BOOT_PORT: u16 = 51820;
/// The default soak: a day of real traffic.
const SOAK_DEFAULT: u64 = 86_400;
/// The migration list: the `WireGuard` networks whose Nodes `firewall:migrate` may move. Phase 1 holds only the nested
/// proof fleet's network; a Node anywhere else is refused with 409 `firewall.migration_not_allowed` and nothing is recorded,
/// so no real Node migrates by accident (docs/reference/firewall-nftables.md#migration).
const MIGRATION_NETWORKS: [(std::net::Ipv4Addr, u8); 1] =
    [(std::net::Ipv4Addr::new(10, 45, 0, 0), 24)];

/// Whether a Node's `WireGuard` address is on the migration list.
fn on_migration_list(wireguard_ip: Option<&str>) -> bool {
    let Some(ip) = wireguard_ip.and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok()) else {
        return false;
    };
    MIGRATION_NETWORKS.iter().any(|(network, prefix)| {
        let mask = u32::MAX.checked_shl(32 - u32::from(*prefix)).unwrap_or(0);
        u32::from(ip) & mask == u32::from(*network) & mask
    })
}

/// The actions a Node's executor must report.
const NEEDED: [&str; 3] = [
    "firewall.policy.apply",
    "firewall.policy.read",
    "firewall.policy.confirm",
];

pub async fn migrate(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: Request,
) -> Response {
    firewall::http(Kind::Migrate, peer, node, request).await
}

/// HTTP and MCP share this admission path. A new run publishes its start after the database commit.
pub async fn admitted(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> (StatusCode, Value) {
    firewall::started(
        admit(peer, node, content, key, request_id).await,
        Kind::Migrate,
        request_id,
    )
    .await
}

/// The request body: an optional `soak_seconds`, 1 to 86400.
fn validated(input: &Value) -> Result<u64, Value> {
    let Some(fields) = input.as_object() else {
        return Err(json!({"body": ["The body must be an object."]}));
    };
    if let Some(unknown) = fields.keys().find(|k| *k != "soak_seconds") {
        return Err(json!({unknown.clone(): ["This field is not accepted."]}));
    }
    match fields.get("soak_seconds") {
        None => Ok(SOAK_DEFAULT),
        Some(value) => value
            .as_u64()
            .filter(|s| (1..=SOAK_DEFAULT).contains(s))
            .ok_or_else(|| json!({"soak_seconds": ["The soak seconds must be an integer from 1 to 86400."]})),
    }
}

fn unavailable(reason: &str) -> Answer {
    error(
        StatusCode::CONFLICT,
        "firewall.executor_unavailable",
        "The Node's executor cannot apply firewall rules.",
        json!({"reason": reason}),
    )
}

async fn admit(
    peer: SocketAddr,
    node: &str,
    content: &[u8],
    key: Admission,
    request_id: &str,
) -> laravel::Result<(Answer, Option<i64>)> {
    let prelude =
        match firewall::prelude(peer, node, content, key, Kind::Migrate, request_id).await? {
            Ok(prelude) => prelude,
            Err(answer) => return Ok((answer, None)),
        };
    let soak = match validated(&prelude.input) {
        Ok(soak) => soak,
        Err(details) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    details,
                ),
                None,
            ));
        }
    };
    let target = &prelude.target;
    if target.platform != "linux" {
        return Ok((
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "firewall.platform_unsupported",
                "Firewall rules require a Linux node.",
                json!({"step": "platform"}),
            ),
            None,
        ));
    }
    let report = engine::node_report(target.id).await.unwrap_or(Value::Null);
    let Some(actions) = report["actions"].as_array() else {
        return Ok((unavailable("no_report"), None));
    };
    if !NEEDED
        .iter()
        .all(|needed| actions.iter().any(|a| a.as_str() == Some(needed)))
    {
        return Ok((unavailable("unsupported"), None));
    }
    let _writer = WRITER.lock().await;
    let mut tx = firewall::admission_transaction().await?;
    let wireguard_ip = tx
        .query("select wireguard_ip as value from nodes where id = ? limit 1")
        .bind(target.id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value);
    if !on_migration_list(wireguard_ip.as_deref()) {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_not_allowed",
                "The Node is not on the firewall migration list.",
                json!({}),
            ),
            None,
        ));
    }
    let already = firewall_policy::backend(&mut tx, target.id).await? == "nft";
    let input =
        json!({"node_id": target.id, "caller_node_id": prelude.consumer, "soak_seconds": soak});
    let id = match firewall::create_operation(
        &mut tx,
        Kind::Migrate,
        target.id,
        &firewall::lock_key(target.id),
        &input,
        prelude.keyed.as_ref(),
        request_id,
    )
    .await?
    {
        Created::New(id) => id,
        Created::Busy => {
            tx.rollback().await?;
            return Ok((firewall::busy(), None));
        }
        Created::Replayed(answer) => {
            tx.rollback().await?;
            return Ok((answer, None));
        }
    };
    if already {
        firewall::skip(
            &mut tx,
            id,
            json!({"backend": "nft", "skipped": "firewall.backend_nft"}),
        )
        .await?;
        let body = firewall::operation_data(&mut tx, id, false).await?;
        tx.commit().await?;
        return Ok((
            (
                StatusCode::ACCEPTED,
                json!({"data": body, "meta": {"request_id": request_id}}),
                None,
            ),
            None,
        ));
    }
    // The complete-diff gate.
    let fact = tx
        .query("select data as value from node_facts where node_id = ? and kind = 'ufw' limit 1")
        .bind(target.id)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let Some(fact) = fact else {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_fact_missing",
                "The Node's agent has not reported its ufw rules.",
                json!({}),
            ),
            None,
        ));
    };
    let catalog = match firewall_desired::desired_rules(&mut tx, target.id).await {
        Ok(catalog) => catalog,
        Err(DesiredError::Db(e)) => return Err(e),
        Err(other) => {
            tx.rollback().await?;
            return Ok((other.answer(), None));
        }
    };
    let rows = tx
        .query("select id, action, port, protocol, source from firewall_rules where node_id = ? order by id")
        .bind(target.id)
        .select_as::<firewall_policy::OperatorRow>()
        .await?;
    let hub: u16 = firewall::vpn_port(&mut tx)
        .await?
        .parse()
        .unwrap_or(BOOT_PORT);
    let sorted = sort(&fact, &catalog, &rows, &[BOOT_PORT, hub]);
    let unsupported: Vec<&Sorted> = sorted
        .iter()
        .filter(|s| s.class == Class::Unsupported)
        .collect();
    if !unsupported.is_empty() {
        tx.rollback().await?;
        return Ok((
            error(
                StatusCode::CONFLICT,
                "firewall.migration_unsupported_rule",
                "The Node has ufw rules Orbit's nftables table cannot express; ufw stays its firewall.",
                json!({"rules": unsupported.iter().map(|s| s.report()).collect::<Vec<_>>()}),
            ),
            None,
        ));
    }
    let at = firewall::now();
    let mut adopted = Vec::new();
    for rule in sorted.iter().filter(|s| s.class == Class::Adopt) {
        let row = rule
            .row
            .as_ref()
            .ok_or_else(|| laravel::abort_with(500, "firewall.adoption_missing"))?;
        let id = tx
            .query("insert into firewall_rules (node_id, action, source, protocol, port, status, label, origin, created_at, updated_at)
                    values (?, ?, ?, ?, ?, 'active', ?, 'ufw-adopted', ?, ?) returning id")
            .bind(target.id).bind(row.action.clone()).bind(row.source.clone()).bind(row.protocol.clone()).bind(row.port.clone())
            .bind(row.label.clone()).bind(at.clone()).bind(at.clone())
            .insert_returning_id()
            .await?
            .ok_or_else(|| laravel::abort_with(500, "firewall rule insert returned no id"))?;
        adopted.push(id);
    }
    let shadow = firewall_policy::compute(&mut tx, target.id, Mode::Shadow, None).await?;
    let Computed::Policy(shadow) = shadow else {
        tx.rollback().await?;
        return Ok((
            firewall_policy::refusal(shadow).unwrap_or_else(firewall::busy),
            None,
        ));
    };
    let enforce = firewall_policy::compute(
        &mut tx,
        target.id,
        Mode::Enforce,
        Some(firewall_policy::CONFIRM_SECONDS),
    )
    .await?;
    let Computed::Policy(enforce) = enforce else {
        tx.rollback().await?;
        return Ok((
            firewall_policy::refusal(enforce).unwrap_or_else(firewall::busy),
            None,
        ));
    };
    let docker = has_docker(&mut tx, target.id).await?;
    let wireguard = target_wireguard(&mut tx, target.id).await?;
    let (steps, inputs) = plan(docker, &shadow, &enforce, wireguard.as_deref());
    let names: Vec<(&str, &str)> = steps.iter().map(|(n, a)| (*n, *a)).collect();
    engine::record_start_with(&mut tx, id, target.id, &names, Some(inputs)).await?;
    engine::merge_state(&mut tx, id, json!({
        "firewall_delays": {"soak": soak.saturating_mul(1000)},
        "firewall_migration": {"adopted": adopted, "sorted": sorted.iter().map(Sorted::report).collect::<Vec<_>>(),
            "generations": {"shadow": shadow["generation"], "enforce": enforce["generation"]}},
    })).await?;
    let body = firewall::operation_data(&mut tx, id, false).await?;
    tx.commit().await?;
    Ok((
        (
            StatusCode::ACCEPTED,
            json!({"data": body, "meta": {"request_id": request_id}}),
            None,
        ),
        Some(id),
    ))
}

/// Whether the Node runs Docker: its `units` fact names `docker.service`.
async fn has_docker(tx: &mut laravel::db::AnyTransaction<'_>, node: i64) -> laravel::Result<bool> {
    let units = tx
        .query("select data as value from node_facts where node_id = ? and kind = 'units' limit 1")
        .bind(node)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .unwrap_or_default();
    Ok(units.contains("\"docker.service\""))
}

async fn target_wireguard(
    tx: &mut laravel::db::AnyTransaction<'_>,
    node: i64,
) -> laravel::Result<Option<String>> {
    Ok(tx
        .query("select wireguard_ip as value from nodes where id = ?")
        .bind(node)
        .select_one_as::<Text>()
        .await?
        .and_then(|t| t.value)
        .filter(|ip| ip.parse::<IpAddr>().is_ok()))
}

/// The boot unit (docs/reference/executor.md#the-nftables-policy).
fn unit() -> String {
    format!(
        "# Managed by Orbit: firewall\n[Unit]\nDescription=Orbit's nftables firewall, loaded before the network\n\
         DefaultDependencies=no\nAfter=nftables.service systemd-modules-load.service local-fs.target\n\
         Before=network-pre.target shutdown.target\nWants=network-pre.target\nConflicts=shutdown.target\n\n\
         [Service]\nType=oneshot\nRemainAfterExit=yes\n\
         ExecStart=/usr/local/libexec/orbit-executor firewall-restore {} {} {BOOT_PORT}\n\n\
         [Install]\nWantedBy=sysinit.target\n",
        firewall_policy::TABLE,
        firewall_policy::WIREGUARD_INTERFACE,
    )
}

/// The steps and their order inputs. `confirm` carries the address the Gateway connects to before it signs.
pub(crate) fn plan(
    docker: bool,
    shadow: &Value,
    enforce: &Value,
    wireguard: Option<&str>,
) -> (Vec<(&'static str, &'static str)>, Value) {
    let root = |mode: &str| json!({"user": "root", "group": "root", "mode": mode});
    let mut steps = Vec::new();
    let mut inputs = serde_json::Map::new();
    if docker {
        steps.push(("docker-forward", "json.ensure"));
        inputs.insert(
            "docker-forward".into(),
            json!({"path": "/etc/docker/daemon.json", "owner": root("0644"),
            "keys": [{"pointer": "/ip-forward-no-drop", "state": "present", "value": true}]}),
        );
    }
    steps.push(("boot-unit", "file.ensure"));
    inputs.insert("boot-unit".into(), json!({"state": "file", "path": UNIT_PATH, "content": {"blob": {"content": unit()}}, "owner": root("0644")}));
    steps.push(("boot-enable", "systemd.unit.ensure"));
    inputs.insert(
        "boot-enable".into(),
        json!({"unit": UNIT, "enabled": true, "state": "running", "budget_ms": 30_000}),
    );
    steps.push(("shadow", "firewall.policy.apply"));
    inputs.insert("shadow".into(), shadow.clone());
    steps.push(("soak", "firewall.policy.read"));
    inputs.insert("soak".into(), json!({}));
    steps.push(("enforce", "firewall.policy.apply"));
    inputs.insert("enforce".into(), enforce.clone());
    steps.push(("confirm", "firewall.policy.confirm"));
    inputs.insert(
        "confirm".into(),
        json!({"generation": enforce["generation"], "_ssh": wireguard}),
    );
    steps.push(("ufw-off", "systemd.unit.ensure"));
    inputs.insert(
        "ufw-off".into(),
        json!({"unit": "ufw.service", "enabled": false, "state": "stopped", "budget_ms": 60_000}),
    );
    steps.push(("flag", "file.ensure"));
    inputs.insert("flag".into(), json!({"state": "file", "path": FLAG_PATH, "content": {"blob": {"content": "nft\n"}}, "owner": root("0644")}));
    (steps, Value::Object(inputs))
}

/// The order a step signs, from its recorded input. `Err(code)` fails the step with that code before any order.
///
/// - `enforce` goes only when the soak read recorded no would-drop at all.
/// - `confirm` goes only after a new TCP connection to the Node's SSH over `WireGuard` succeeded: without the confirm the
///   executor restores the shadow policy by itself.
/// - A file step's inline content is published to the Node's content store first.
/// - A policy goes as a blob of its JSON: a Node's whole policy outgrows an order's 4096 bytes. Its digest is its content's,
///   so a resend names the same blob.
pub(crate) async fn order_input(
    _id: i64,
    step: &StepRow,
    recorded: &Value,
    outputs: &Outputs,
) -> laravel::Result<Result<Value, &'static str>> {
    let mut order = recorded.clone();
    match step.name.as_str() {
        "enforce" => {
            let soak = outputs
                .get("soak")
                .and_then(|o| o.output.as_deref())
                .and_then(|o| serde_json::from_str::<Value>(o).ok());
            let quiet = soak.as_ref().is_some_and(|read| {
                read["would_drop"]["packets"] == 0
                    && read["would_drop"]["flow_count"] == 0
                    && read["live"]["mode"] == "shadow"
            });
            if !quiet {
                return Ok(Err("firewall.migration_would_drop"));
            }
        }
        "confirm" => {
            let address = order.as_object_mut().and_then(|o| o.remove("_ssh"));
            let Some(ip) = address
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|ip| ip.parse::<IpAddr>().ok())
            else {
                return Ok(Err("firewall.migration_ssh_unreachable"));
            };
            let reached = tokio::time::timeout(
                Duration::from_secs(5),
                tokio::net::TcpStream::connect((ip, 22)),
            )
            .await;
            if !matches!(reached, Ok(Ok(_))) {
                return Ok(Err("firewall.migration_ssh_unreachable"));
            }
        }
        _ => {}
    }
    if step.action == engine::POLICY_ACTION {
        order = json!({"blob": {"content": order.to_string()}});
    }
    if step.action == "file.ensure" || step.action == engine::POLICY_ACTION {
        engine::put_content(step.node_id, &mut order).await?;
    }
    Ok(Ok(order))
}

/// The success projection: the Node's backend is `nft`.
pub(crate) async fn succeeded(
    tx: &mut laravel::db::AnyTransaction<'_>,
    node: i64,
    state: &Value,
) -> laravel::Result<Value> {
    tx.query("update nodes set firewall_backend = 'nft' where id = ?")
        .bind(node)
        .statement()
        .await?;
    Ok(
        json!({"backend": "nft", "generation": state["firewall_migration"]["generations"]["enforce"],
        "adopted": state["firewall_migration"]["adopted"], "sorted": state["firewall_migration"]["sorted"]}),
    )
}

// ---------------------------------------------------------------------------------------------------------------------
// The complete-diff gate

/// Where a live ufw rule goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Catalog,
    Row,
    Floor,
    Retire,
    Adopt,
    Unsupported,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Self::Catalog => "catalog",
            Self::Row => "row",
            Self::Floor => "floor",
            Self::Retire => "retire",
            Self::Adopt => "adopt",
            Self::Unsupported => "unsupported",
        }
    }
}

/// An operator rule to adopt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Adopted {
    pub action: String,
    pub port: String,
    pub protocol: String,
    pub source: String,
    pub label: Option<String>,
}

/// One live rule and where it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sorted {
    pub class: Class,
    pub rule: Value,
    pub note: String,
    pub row: Option<Adopted>,
}

impl Sorted {
    fn report(&self) -> Value {
        json!({"class": self.class.name(), "comment": self.rule["comment"], "rule": self.rule, "note": self.note})
    }
}

fn any_address(value: &str) -> bool {
    matches!(value, "any" | "0.0.0.0/0" | "::/0" | "")
}

fn source_of(value: &str) -> String {
    if any_address(value) {
        "any".to_owned()
    } else {
        value
            .trim_end_matches("/32")
            .trim_end_matches("/128")
            .to_owned()
    }
}

fn text<'a>(rule: &'a Value, key: &str) -> &'a str {
    rule[key].as_str().unwrap_or("")
}

/// Whether a catalog allow already admits everything this live allow admits.
fn covered(rule: &Value, by: &DesiredRule) -> bool {
    let port = text(rule, "port");
    by.action == "allow"
        && text(rule, "action") == "allow"
        && by.direction == text(rule, "direction")
        && by.interface.as_deref() == rule["in_interface"].as_str()
        && by.out_interface.as_deref() == rule["out_interface"].as_str()
        && (by.source == "any" || by.source == source_of(text(rule, "source")))
        && (any_address(&by.destination) || by.destination == source_of(text(rule, "destination")))
        && (by.port == "any" || by.port == port)
        && (by.protocol == "any" || by.protocol == text(rule, "protocol"))
}

/// Sorts every live ufw rule of the agent's `ufw` fact. Both families of one tuple are one rule.
pub(crate) fn sort(
    fact: &Value,
    catalog: &[DesiredRule],
    rows: &[firewall_policy::OperatorRow],
    ports: &[u16],
) -> Vec<Sorted> {
    let mut seen: Vec<Value> = Vec::new();
    let mut out = Vec::new();
    for rule in fact["rules"].as_array().into_iter().flatten() {
        let mut key = rule.clone();
        if let Some(object) = key.as_object_mut() {
            object.remove("family");
            for field in ["source", "destination"] {
                if let Some(value) = object.get(field).and_then(Value::as_str).map(source_of) {
                    object.insert(field.into(), json!(value));
                }
            }
        }
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(sort_one(rule, catalog, rows, ports));
    }
    out
}

fn sort_one(
    rule: &Value,
    catalog: &[DesiredRule],
    rows: &[firewall_policy::OperatorRow],
    ports: &[u16],
) -> Sorted {
    let sorted = |class, note: &str, row| Sorted {
        class,
        rule: rule.clone(),
        note: note.to_owned(),
        row,
    };
    if rule["unreadable"] == true {
        return sorted(
            Class::Unsupported,
            "the agent could not read this rule",
            None,
        );
    }
    let comment = text(rule, "comment");
    let action = text(rule, "action");
    let direction = text(rule, "direction");
    let port = text(rule, "port");
    let protocol = text(rule, "protocol");
    let source = source_of(text(rule, "source"));
    let plain = direction == "in"
        && rule["in_interface"].is_null()
        && rule["out_interface"].is_null()
        && any_address(text(rule, "destination"))
        && matches!(text(rule, "source_port"), "any" | "")
        && rule["app"] != true
        && matches!(protocol, "tcp" | "udp" | "any");
    if catalog.iter().any(|c| c.comment == comment) {
        return sorted(Class::Catalog, "rendered from the role catalog", None);
    }
    if plain && matches!(action, "allow" | "deny") {
        let row_port = if port == "any" {
            "1:65535".to_owned()
        } else {
            port.to_owned()
        };
        if rows.iter().any(|r| {
            r.action == action
                && r.port == row_port
                && r.protocol == protocol
                && r.source.as_deref().unwrap_or("any") == source
        }) {
            return sorted(Class::Row, "a recorded firewall rule", None);
        }
    }
    let floor_port = port.parse::<u16>().ok();
    if action == "allow"
        && direction == "in"
        && protocol == "udp"
        && source == "any"
        && floor_port.is_some_and(|p| ports.contains(&p))
    {
        return sorted(
            Class::Floor,
            "the executor's floor opens the WireGuard port",
            None,
        );
    }
    if action == "allow"
        && direction == "in"
        && protocol == "tcp"
        && port == "22"
        && rule["in_interface"].as_str() == Some(firewall_policy::WIREGUARD_INTERFACE)
    {
        return sorted(
            Class::Floor,
            "the executor's floor allows SSH over WireGuard",
            None,
        );
    }
    if let Some(by) = catalog.iter().find(|c| covered(rule, c)) {
        return sorted(Class::Retire, &format!("covered by {}", by.comment), None);
    }
    if comment.starts_with("orbit:") || comment == "orbit" || comment.starts_with("orbit ") {
        return sorted(
            Class::Unsupported,
            "an Orbit rule the catalog does not render",
            None,
        );
    }
    if plain
        && matches!(action, "allow" | "deny")
        && (port == "any"
            || port
                .split(':')
                .all(|p| p.parse::<u16>().is_ok_and(|n| n > 0)))
    {
        let row = Adopted {
            action: action.to_owned(),
            port: if port == "any" {
                "1:65535".to_owned()
            } else {
                port.to_owned()
            },
            protocol: protocol.to_owned(),
            source,
            label: (!comment.is_empty()).then(|| comment.to_owned()),
        };
        return sorted(Class::Adopt, "adopted as a firewall rule", Some(row));
    }
    // A deny Orbit cannot express is never retired: a catalog, recorded or adopted allow comes before the drop policy and
    // could admit the very traffic it dropped (`deny in on eth0 to any port 5432` beside `allow 5432/tcp`).
    sorted(
        Class::Unsupported,
        "a shape Orbit's firewall rules cannot express",
        None,
    )
}

#[cfg(test)]
#[path = "firewall_migrate_tests.rs"]
mod tests;
