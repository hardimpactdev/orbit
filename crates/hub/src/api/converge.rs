//! `node:converge`: one node (`POST /nodes/{node}/converge`), or a list of nodes or every node
//! (`POST /nodes/converge`).
//!
//! Both admit from recorded state only (no live preflight), hold the target nodes and start one
//! `node.converge` Operation that converges every target at once ([`crate::operations::converge`]).

use std::collections::{HashMap, HashSet};

use axum::{body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use orbit_proto::{is_singleton_role, ownership_name};
use serde::Deserialize;
use serde_json::json;

use super::{
    ApiError, ApiResult, accepted,
    nodes::{
        check_managed_node_eligible, check_role, ensure_no_node_claim,
        ensure_no_running_node_operation,
    },
    optional_json,
};
use crate::{
    AppState, db,
    locks::{Key, ResourceKind},
    operations::{
        self,
        converge::{DeferredAgentPin, Target},
        kind,
    },
};

pub use orbit_hub_core::operations::kinds::CONVERGE_MANY as MANY;

pub fn routes(route: &mut super::Api<'_>) {
    route.post("node:converge", "/nodes/{node}/converge", node_converge);
    route.post("node:converge:many", "/nodes/converge", many_converge);
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct NodeBody {
    /// Explicit operator request only. Never inherited by a host or fleet converge.
    provider_template: Option<String>,
    /// Limits role work and skips Tools. Host checks still run.
    roles: Option<Vec<String>>,
    /// Run every item, even one the node reports in sync.
    #[serde(default)]
    full: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ManyBody {
    /// The nodes to converge; every node when absent.
    nodes: Option<Vec<String>>,
    #[serde(default)]
    full: bool,
}

/// Validates any requested role scope for `node` (before taking the per-node lock).
fn validate_scope(node: &db::Node, scope: Option<&[String]>, single: bool) -> ApiResult<()> {
    // Managed Macs receive settings and the approved provider CLIs, never the Linux fleet or role plan. An empty scope
    // asks for host work only, so it needs no Mac setting.
    if single
        && node.platform == "macos"
        && node.agent
        && scope.map_or(
            node.settings.configures_mac_host() || node.settings.remote_control_terminal.is_some(),
            <[String]>::is_empty,
        )
    {
        return Ok(());
    }
    check_managed_node_eligible(node, "Converging requires a managed Linux Node.")?;
    if let Some(scope) = scope {
        for role in scope {
            check_role(role)?;
            if !node.roles.iter().any(|r| ownership_name(&r.role) == role) {
                return Err(ApiError::validation(
                    "roles",
                    format!("node {} has no role {role}", node.name),
                ));
            }
        }
    }
    Ok(())
}

/// What converging `node` would converge: its assigned roles and its Tools, or only the roles in
/// `scope` when given. Refuses converging any singleton role already held by another node
/// (`422 node.role_conflict`, matching Orbit's `RoleAssignmentException`).
async fn admit(
    node: &db::Node,
    scope: Option<&[String]>,
    batch_singletons: &mut HashMap<String, String>,
) -> ApiResult<Target> {
    if let Some(r) = node
        .roles
        .iter()
        .find(|r| matches!(r.status.as_str(), "pending" | "removing"))
    {
        return Err(ApiError::conflict(
            "node.busy",
            format!(
                "role {} on node {} is changing",
                ownership_name(&r.role),
                node.name
            ),
        ));
    }
    let target = Target::of(node, scope);
    for (role, _) in &target.roles {
        if !is_singleton_role(role) {
            continue;
        }
        if let Some(holder) = db::other_role_holder(role, &node.name).await? {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                format!(
                    "Role [{}] is already assigned to node [{holder}].",
                    ownership_name(role)
                ),
            ));
        }
        if let Some(holder) = batch_singletons.get(ownership_name(role)) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "node.role_conflict",
                format!(
                    "Role [{}] is already assigned to node [{holder}].",
                    ownership_name(role)
                ),
            ));
        }
        batch_singletons.insert(ownership_name(role).to_owned(), node.name.clone());
    }
    Ok(target)
}

/// A recorded converge and its exclusive Hub FIFO ownership. Start it only after admission commits.
#[derive(Debug)]
pub(crate) struct Admitted {
    pub operation: db::Operation,
    targets: Vec<Target>,
    full: bool,
    deferred_agent_pin: Option<Box<DeferredAgentPin>>,
}

impl Admitted {
    pub fn start(self, state: &AppState) {
        let origin = operations::converge::Origin::of(&self.operation.input);
        operations::run(state, self.operation, move |s| {
            operations::converge::run_with_pin(
                s,
                self.targets,
                self.full,
                self.deferred_agent_pin.map(|pin| *pin),
                origin,
            )
        });
    }
}

/// Admits a batch an operator starts. The caller owns the transaction.
pub(crate) async fn admit_many(
    state: &AppState,
    names: &[String],
    full: bool,
) -> ApiResult<Admitted> {
    admit_operation(
        state,
        MANY,
        json!({"nodes": names, "full": full, "operator": true}),
        names,
        None,
        full,
        None,
    )
    .await
}

/// Shares batch admission with fleet release automation. When all target nodes are immediately
/// free (`Status::Running`), applies `repin` pins inside the caller's admission transaction; when
/// earlier shared work holds any target node (`Status::Queued`), defers the pins until exclusive
/// Hub FIFO ownership of every target node is acquired.
pub(crate) async fn admit_fleet(
    state: &AppState,
    names: &[String],
    repin: &[db::tools::Tool],
    agent_pin: Option<DeferredAgentPin>,
) -> ApiResult<Admitted> {
    // Keep host adoption in the Conn Server worker, even on a retry or FIFO resume.
    let input = json!({"nodes": names, "full": false, "agent_fleet": true});
    let mut admitted = admit_operation(state, MANY, input, names, None, false, None).await?;
    if let Some(pin) = agent_pin {
        if admitted.operation.status == db::Status::Running {
            let now = chrono::Utc::now();
            for tool in repin {
                let Some(node) = db::get_node(&tool.node).await? else {
                    continue;
                };
                let Some(platform) = orbit_hub_core::release_assets::Platform::for_node(&node)
                    .filter(|p| p.is_linux())
                else {
                    continue;
                };
                let Some(release) = pin.release_for(platform) else {
                    continue;
                };
                db::tools::set_intent(
                    tool.id,
                    Some(&pin.sha),
                    tool.apt_repository_id,
                    Some(release),
                    &tool.status,
                    now,
                )
                .await?;
            }
        } else {
            // Persist the deferred pin in `operations.params` so a restart while queued preserves it. It joins what is
            // stored, which names the nodes by their identities.
            db::sql("UPDATE operations SET params = json_set(params, '$.deferred_agent_pin', json(?2)) WHERE id = ?1")?
                .bind(admitted.operation.id.to_string())
                .bind(json!(pin).to_string())
                .update()
                .await?;
            admitted.operation.input["deferred_agent_pin"] = json!(pin);
            admitted.deferred_agent_pin = Some(Box::new(pin));
        }
    }
    Ok(admitted)
}

/// Shares single-node (optionally role-scoped) admission with automation. The caller owns the
/// transaction.
pub(crate) async fn admit_node(
    state: &AppState,
    node: &str,
    roles: Option<&[String]>,
    full: bool,
) -> ApiResult<Admitted> {
    let names = [node.to_owned()];
    admit_operation(
        state,
        node,
        json!({"roles": roles, "full": full}),
        &names,
        roles,
        full,
        None,
    )
    .await
}

/// Refuses a converge while a Hub release is open, which would restart the Hub under it. Inside the admission's
/// transaction, as the release's own check for an open converge is, so one of the two always sees the other.
async fn ensure_no_hub_release() -> ApiResult<()> {
    if crate::hub_release::records::active().await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "A Hub release is in progress. Converge again once it ended.",
        ));
    }
    Ok(())
}

async fn admit_operation(
    state: &AppState,
    op_node: &str,
    input: serde_json::Value,
    names: &[String],
    scope: Option<&[String]>,
    full: bool,
    deferred_agent_pin: Option<DeferredAgentPin>,
) -> ApiResult<Admitted> {
    ensure_no_hub_release().await?;
    ensure_no_node_claim(state, names).await?;
    let mut targets = Vec::with_capacity(names.len());
    let mut batch_singletons = HashMap::new();
    for name in names {
        ensure_no_running_node_operation(name).await?;
        let n = db::get_node(name)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))?;
        validate_scope(&n, scope, op_node != MANY)?;
        targets.push(admit(&n, scope, &mut batch_singletons).await?);
    }
    let operation = operations::record(op_node, kind::NODE_CONVERGE, input).await?;
    Ok(Admitted {
        operation,
        targets,
        full,
        deferred_agent_pin: deferred_agent_pin.map(Box::new),
    })
}

/// How long a Mac's pending settings wait before trying again while another Operation holds the Mac.
const MAC_BUSY_RETRY: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 50 } else { 5_000 });

/// Starts one converge of the managed Mac `name` when it has yet to keep the Hub's key or origin, or its host settings or its device
/// Tools are not in place ([`crate::converge::mac_pending`]). While another Operation holds the Mac it waits and looks
/// again, so a switch that moves during a converge gets the next one. It ends once a converge started, nothing is pending,
/// or the Mac is away: its return starts this again. A failed converge is not repeated here.
pub(crate) fn reconcile_mac(state: AppState, name: String) {
    laravel::task::spawn(async move {
        loop {
            match converge_pending_mac(&state, &name).await {
                Ok(()) => return,
                Err(error) if error.status() == StatusCode::CONFLICT => {
                    tokio::time::sleep(MAC_BUSY_RETRY).await;
                }
                Err(error) => {
                    tracing::warn!(node = %name, code = error.code, "could not apply the Mac's settings");
                    return;
                }
            }
        }
    });
}

fn is_device_tool(tool: &db::tools::Tool) -> bool {
    orbit_proto::tool_pins::DEVICE_TOOLS
        .iter()
        .any(|wanted| wanted.manager == tool.manager && wanted.package == tool.package)
}

async fn converge_pending_mac(state: &AppState, name: &str) -> ApiResult<()> {
    let Some(node) = db::get_node(name).await? else {
        return Ok(());
    };
    if node.platform != "macos" || !node.agent || !state.presence.is_online(name) {
        return Ok(());
    }
    // Before the comparison: a converge under way may still send the settings a newer change replaced, and the last
    // report says nothing about them yet.
    ensure_no_node_claim(state, &[name.to_owned()]).await?;
    ensure_no_running_node_operation(name).await?;
    let records = db::tools::list(name).await?;
    let report = state.node_states.latest(name);
    let known = state.node_states.known_roles(name);
    let agent = state.presence.online_agent(name);
    let hub_key = db::hub_key::public_key().await?;
    let hub = crate::converge::HubFacts {
        key: &hub_key,
        url: state.hub_url.as_deref(),
    };
    // What it keeps of the Hub and the settings never wait for a Tool. The Tools wait for another caller's open write, whose outcome
    // decides what is missing.
    let devices = state.nats_keys.devices_order(&node);
    if !hub.pending(agent.as_ref(), &known)
        && !crate::converge::mac_screen_pending(&node, report.as_ref())
        && !crate::converge::mac_devices_pending(devices.as_ref(), report.as_ref(), &known)
    {
        if node.settings.offers_devices() {
            for tool in records.iter().filter(|t| is_device_tool(t)) {
                if db::has_open_tool_operation(tool.id).await? {
                    return Err(ApiError::conflict(
                        "operation.target_busy",
                        "Another Operation writes a device Tool.",
                    ));
                }
            }
        }
        if !crate::converge::mac_pending(
            &node,
            hub,
            devices.as_ref(),
            &records,
            report.as_ref(),
            agent.as_ref(),
            &known,
        ) {
            return Ok(());
        }
    }
    // A Mac nobody configured takes host work only: the Hub's key and origin, and the provider CLIs it runs.
    let scope = (!node.settings.configures_mac_host()).then_some(&[][..]);
    super::transaction(async || admit_node(state, name, scope, false).await)
        .await?
        .start(state);
    Ok(())
}

/// Has Macs keep the Hub's key and origin, and applies the settings they missed while the Hub was down and a new release's device Tool
/// pins. Call it once the
/// interrupted Operations resumed, so none runs twice.
pub(crate) async fn reconcile_macs(state: &AppState) -> db::Result<()> {
    for node in db::list_nodes(None, i64::MAX as usize).await? {
        if node.platform == "macos" && node.agent {
            reconcile_mac(state.clone(), node.name);
        }
    }
    Ok(())
}

/// Has `node`, or every node, hold its current Remote Control Terminal order
/// ([`operations::converge::converge_terminal`]). A node that is away or cannot run Terminal is left alone: its return and
/// each of its reports start this again.
pub(crate) fn reconcile_terminals(state: AppState, node: Option<String>) {
    const CAPABILITY: &str = orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY;
    let able = state.node_states.nodes_supporting(CAPABILITY);
    for name in able {
        if node.as_ref().is_some_and(|node| *node != name) || !state.presence.is_online(&name) {
            continue;
        }
        // At most one check waits for the send under way. It reads the records in its turn, so it stands for this one too.
        let Ok(waiting) = state
            .locks
            .try_claim([Key::new(ResourceKind::TerminalCheck, &name)])
        else {
            continue;
        };
        let state = state.clone();
        laravel::task::spawn(async move {
            let sent = async {
                let turn = operations::converge::terminal_turn(&state, &name).await?;
                drop(waiting);
                let order = uuid::Uuid::new_v4().to_string();
                operations::converge::converge_terminal(&state, &name, false, order, turn).await
            };
            if let Err(error) = sent.await {
                // The code alone: the text is the agent's own.
                tracing::warn!(node = %name, code = error.code(), "Remote Control Terminal order failed");
            }
        });
    }
}

fn start(state: &AppState, admitted: Admitted) -> Response {
    let response = accepted(admitted.operation.clone());
    admitted.start(state);
    response
}

/// A template refresh waits in the Mac FIFO as its `queued` Operation, holding nothing. Asking
/// again for the same template and approved provider CLIs while one is open answers that Operation,
/// also while the Mac is offline or after a Hub build that changed other packages.
async fn admit_provider_template(
    state: &AppState,
    node: &str,
    name: &str,
) -> ApiResult<(
    db::Operation,
    Option<orbit_proto::provider_template::Target>,
)> {
    use crate::hub_release::VERSION;
    let record = db::get_node(node)
        .await?
        .ok_or_else(|| ApiError::not_found("Node not found."))?;
    let approved = db::provider_approval::load()
        .await?
        .mac_clis()
        .ok_or_else(|| {
            ApiError::conflict(
                "node.busy",
                "The Hub is still reading which provider CLIs the fleet runs. Ask again shortly.",
            )
        })?;
    if let Some(open) = db::sql(
        "SELECT id FROM operations
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind = 'node.converge' AND status IN ('queued', 'running')
           AND json_extract(params, '$.provider_template.name') = ?2
           AND json_extract(params, '$.provider_template.provider_clis') = ?3
         ORDER BY rowid LIMIT 1",
    )?
    .bind(node)
    .bind(name)
    .bind(json!(approved).to_string())
    .scalar::<String>()
    .await?
    .and_then(|id| id.parse().ok())
    {
        let op = db::get_operation(open)
            .await?
            .ok_or_else(|| ApiError::not_found("Operation not found."))?;
        return Ok((op, None));
    }
    ensure_no_hub_release().await?;
    let ineligible = || {
        ApiError::conflict(
            "node.busy",
            "Provider refresh requires an online Mac with task_instances on that reports this template.",
        )
    };
    if !record.agent
        || record.platform != "macos"
        || record.seal_key.is_none()
        || record.nats_key.is_none()
        || !db::extensions::is_enabled("tasks").await?
        || !operations::provider_template::reported(state, node, name)
    {
        return Err(ineligible());
    }
    let host = laravel::resolve::<dyn orbit_extension::Host>().await?;
    let facts = host
        .node(node)
        .await?
        .filter(orbit_extension::NodeFacts::in_mac_task_pool)
        .ok_or_else(ineligible)?;
    let target = orbit_proto::provider_template::Target {
        node: node.to_owned(),
        name: name.to_owned(),
        max_concurrent_vms: facts.max_concurrent_vms,
        recipe_revision: VERSION.to_owned(),
        install: orbit_proto::provider_template::Install::ProviderClis(Box::new(approved.clone())),
    };
    let op = operations::record_waiting(
        node,
        kind::NODE_CONVERGE,
        json!({"provider_template": target}),
    )
    .await?;
    Ok((op, Some(target)))
}

/// Requests a refresh of the provider CLIs in the VM template `name` of `node` and starts its job. Also answers
/// whether it is new, not a refresh that was open already.
pub(crate) async fn refresh_provider_template(
    state: &AppState,
    node: &str,
    name: &str,
) -> ApiResult<(db::Operation, bool)> {
    let (op, target) =
        super::transaction(async || admit_provider_template(state, node, name).await).await?;
    let new = target.is_some();
    if let Some(target) = target {
        operations::run_claiming(state, op.clone(), move |s| {
            operations::provider_template::run(s, target)
        });
    }
    Ok((op, new))
}

async fn node_converge(
    state: Inject<AppState>,
    Path(node): Path<String>,
    bytes: Bytes,
) -> ApiResult<Response> {
    let b: NodeBody = optional_json(&bytes)?;
    if let Some(name) = b.provider_template {
        if b.full
            || b.roles.is_some()
            || !orbit_extension::MacRunner::valid_template(&name)
            || name.starts_with("orbit-task-")
            || name.starts_with("orbit-converge-")
        {
            return Err(ApiError::validation(
                "provider_template",
                "Name a single VM template without roles or full.",
            ));
        }
        let (op, _) = refresh_provider_template(&state, &node, &name).await?;
        return Ok(accepted(op));
    }
    let n = db::get_node(&node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    validate_scope(&n, b.roles.as_deref(), true)?;
    let input = json!({"roles": b.roles, "full": b.full, "operator": true});
    let admitted = super::transaction(async || {
        admit_operation(
            &state,
            &node,
            input,
            std::slice::from_ref(&node),
            b.roles.as_deref(),
            b.full,
            None,
        )
        .await
    })
    .await?;
    Ok(start(&state, admitted))
}

async fn many_converge(state: Inject<AppState>, bytes: Bytes) -> ApiResult<Response> {
    let b: ManyBody = optional_json(&bytes)?;
    let names = match b.nodes {
        None => db::list_nodes(None, i64::MAX as usize)
            .await?
            .into_iter()
            .filter(|n| n.agent && n.platform == "linux")
            .map(|n| n.name)
            .collect(),
        Some(names) => {
            let mut seen = HashSet::new();
            for name in &names {
                if !seen.insert(name) {
                    return Err(ApiError::validation(
                        "nodes",
                        format!("node {name} is listed more than once"),
                    ));
                }
            }
            names
        }
    };
    if names.is_empty() {
        return Err(ApiError::validation(
            "nodes",
            "there is no node to converge",
        ));
    }
    let admitted = super::transaction(async || admit_many(&state, &names, b.full).await).await?;
    Ok(start(&state, admitted))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU16;

    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::state::{NodeState, RoleState};
    use serde_json::{Value, json};

    use crate::api::tests::{TestState, call, finished, state};
    use crate::db;
    use crate::locks::{Key, ResourceKind};

    /// A node with `roles` at the given statuses.
    /// A second node's row of `role`, even a `failed` one, is refused by the database itself.
    async fn second_row_is_refused(role: &str) {
        let (held, other) = (format!("{role}-held"), format!("{role}-other"));
        node(&held, &[(role, "failed")]).await;
        db::insert_node(&other, "h", &[], Utc::now()).await.unwrap();
        assert!(
            db::set_role(&other, role, "failed", Utc::now())
                .await
                .is_err()
        );
        db::delete_role(&held, role).await.unwrap();
    }

    async fn node(name: &str, roles: &[(&str, &str)]) {
        db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
        for (role, status) in roles {
            db::set_role(name, role, status, Utc::now()).await.unwrap();
        }
        // A websocket node in sync holds the current app registry.
        if roles.iter().any(|(role, _)| *role == "websocket") {
            let v = crate::db::websockets::version().await.unwrap();
            crate::db::websockets::record_node(&crate::db::websockets::NodeRecord {
                node: name.into(),
                epoch: v.epoch,
                revision: v.revision,
                address: "10.0.0.7".into(),
                bridge_address: None,
                applied_at: Utc::now(),
            })
            .await
            .unwrap();
        }
    }

    /// The node reports `roles` installed, each in sync or not, while online.
    async fn report(state: &TestState, name: &str, roles: &[(&str, bool)]) {
        let now = Utc::now();
        if !state.presence.is_online(name) {
            state
                .presence
                .test_put(crate::presence::test_beat(name), now);
        }
        let roles = roles
            .iter()
            .map(|(r, in_sync)| {
                let applied = if *in_sync { "p" } else { "old" };
                let state = RoleState {
                    planned: "p".into(),
                    applied: Some(applied.into()),
                    drift: vec![],
                };
                (r.to_string(), state)
            })
            .collect();
        state.node_states.record(
            NodeState {
                provider_clis: None,
                apt_auto_upgrades_disabled: None,
                fleet_root_ca_sha256: None,
                reboot_required: false,
                kernel: None,
                time: None,
                dns: None,
                wireguard_peer: None,
                wireguard: None,
                broker: None,
                dns_resolution: None,
                instance_power: Default::default(),
                remote_control: None,
                vm_observations: Default::default(),
                devices: None,
                device_settings: None,
                remote_control_terminal: None,
                remote_control_terminal_digest: None,
                vm_templates: Vec::new(),
                database_sizes: None,
                running_vm_templates: Vec::new(),
                vm_template_clis: None,
                lan_addresses: Vec::new(),
                agent: None,
                boot_id: None,
                seq: 0,
                extra_capabilities: Vec::new(),
                apple_signing_team_id: None,
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
                node: name.into(),
                observed_at: now,
                roles,
                tools: BTreeMap::new(),
                tool_names: BTreeMap::new(),
                tool_updates: BTreeMap::new(),
                tool_updates_checked_at: None,
                packages: Default::default(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                pki: crate::pki::reported(name).await,
                runtimes: None,
                development_mail: None,
                conn_server: None,
                conn_server_observation: None,
                bridge_address: None,
                apt_repositories: Default::default(),
                firewall: Some(orbit_proto::firewall::FirewallState {
                    mode: orbit_proto::firewall::PolicyMode::Enforce,
                    detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                    transport_ports: Some(state.firewall_ports.transport()),
                    in_sync: Some(true),
                    unconfirmed: None,
                    emergency_open: None,
                    unsettled: Default::default(),
                    revoking: false,
                    ssh_ports: None,
                    boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
                    access: None,
                    switch: None,
                    retirement: None,
                    wireguard_listen_port: None,
                    applied: None,
                }),
                reserved: BTreeMap::new(),
            },
            now,
        );
    }

    async fn post(state: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        call(state, Method::POST, uri, body).await
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_show_reports_stale_hub_transport_ports(app: Application) {
        let state = state(&app).await;
        // The broker owner is compared the same way as the Hub node.
        for (name, role) in [("n1", "hub"), ("n2", "nats")] {
            node(name, &[(role, "active")]).await;
            crate::presence::test_heartbeat(name, Utc::now())
                .await
                .unwrap();
            report(&state, name, &[(role, true)]).await;
            let mut observed = state.node_states.latest(name).unwrap();
            let firewall = observed.firewall.as_mut().unwrap();
            firewall.transport_ports.as_mut().unwrap().realtime = NonZeroU16::new(4423);
            state.node_states.record(observed, Utc::now());

            let (status, body) =
                call(&state, Method::GET, &format!("/api/v1/nodes/{name}"), None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let node = &body["data"];
            assert_eq!(node["health"], "drifted", "{role}: {body}");
            let items = node["drift"]["items"].as_array().unwrap();
            let role_item = items
                .iter()
                .find(|item| {
                    item["family"] == "role"
                        && item["resource"] == orbit_proto::ownership_name(role)
                })
                .unwrap();
            assert_eq!(role_item["matches"], true, "{role}: {body}");
            let firewall = items
                .iter()
                .find(|item| item["family"] == "firewall")
                .unwrap();
            assert_eq!(
                firewall["drift"],
                json!(["firewall.transport_ports_mismatch"])
            );
            assert_eq!(firewall["matches"], false);
            assert_eq!(firewall["unverifiable"], false);
        }
    }

    /// Only a converge of the `nats` singleton role carries the Hub-prepared broker config, and only for a node with a
    /// WireGuard address to listen on. It holds public keys and the pinned `nats-server`, never the seed.
    #[laravel::test(app = crate::app::testing)]
    async fn the_nats_singleton_role_converge_carries_the_hub_broker_config(app: Application) {
        let state = state(&app).await;
        node("broker", &[("nats", "active")]).await;
        let hub: &crate::AppState = &state;
        let roles = |names: &[&str]| names.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>();
        let params = |names: &[&str]| {
            let roles = roles(names);
            async move {
                crate::operations::converge::broker_params(hub, "broker", &roles)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(params(&["nats"]).await, None, "no WireGuard address yet");
        db::vpn::set_wireguard_ip("broker", Some("10.44.0.9".parse().unwrap()))
            .await
            .unwrap();
        assert_eq!(params(&["websocket"]).await, None);
        let broker = params(&["nats"]).await.unwrap();
        assert_eq!(broker["listen"], "10.44.0.9:4222");
        assert_eq!(
            broker["authorization"],
            json!({"issuer": state.nats_keys.authorization().issuer, "hub": state.nats_keys.legacy_user()})
        );
        // Once the rotation admits the new user, a converge carries both to the broker, whatever this Hub started with.
        db::nats_user::set(db::nats_user::Phase::Admitted)
            .await
            .unwrap();
        let both = params(&["nats"]).await.unwrap();
        assert_eq!(
            both["authorization"]["gateway"],
            state.nats_keys.legacy_user()
        );
        assert!(
            both["authorization"]["hub"]
                .as_str()
                .unwrap()
                .starts_with('U')
        );
        assert_eq!(
            broker["server"]["version"],
            orbit_proto::nats::NATS_SERVER_VERSION
        );
        assert_eq!(broker["websocket"], Value::Null);
        assert!(!broker.to_string().contains(&state.nats_keys.connect_seed()));
    }

    /// An app-dev converge carries each active development Instance's recorded address, so the agent pins a running
    /// container that predates address pinning to the upstream Caddy routes to. Other roles carry none.
    #[laravel::test(app = crate::app::testing)]
    async fn an_app_dev_converge_carries_the_recorded_development_addresses(app: Application) {
        let _state = state(&app).await;
        node(
            "n1",
            &[
                ("app-dev", "active"),
                ("websocket", "active"),
                ("database", "active"),
            ],
        )
        .await;
        node("n2", &[("app-dev", "active")]).await;
        for query in [
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
              VALUES (1, 'p', 'p', 'PPP', 'laravel', 'public', 't', 't')",
            "INSERT INTO instances (id, project_id, node, name, status, kind, address, created_at, updated_at) VALUES
              (3, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'default', 'active', 'development', '10.253.0.30', 't', 't'),
              (4, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'feat', 'active', 'development', '10.253.0.40', 't', 't'),
              (5, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'new', 'creating', 'development', NULL, 't', 't'),
              (6, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'gone', 'destroying', 'development', '10.253.0.60', 't', 't'),
              (7, 1, (SELECT id FROM nodes WHERE name = 'n1'), 'live', 'active', 'production', '10.253.0.70', 't', 't'),
              (8, 1, (SELECT id FROM nodes WHERE name = 'n2'), 'other', 'active', 'development', '10.253.0.80', 't', 't')",
        ] {
            db::sql(query).unwrap().statement().await.unwrap();
        }
        let target = |node: &db::Node| crate::operations::converge::Target::of(node, None);
        let n1 = target(&db::get_node("n1").await.unwrap().unwrap());

        let role_params = |roles: &[&str]| {
            let (n1, roles) = (
                n1.clone(),
                roles.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>(),
            );
            async move {
                crate::operations::converge::role_params(&n1, &roles, false, "orbit", None, "")
                    .await
                    .unwrap()
            }
        };
        let params = role_params(&["app-dev"]).await;
        assert_eq!(params["database_servers"], json!([]));
        assert_eq!(
            params["instances"],
            json!([{"id": 3, "address": "10.253.0.30"}, {"id": 4, "address": "10.253.0.40"}])
        );
        let params = role_params(&["websocket"]).await;
        assert!(params.get("instances").is_none(), "{params}");

        // A node with an app role serves the default PHP minor and every minor its Instances run, whatever their
        // status: a Project created before the runtime columns runs PHP 8.5.
        assert_eq!(params["runtimes"], json!({"php": ["8.5"], "bun": []}));
        let bun = orbit_proto::runtimes::bun().default;
        db::instances::set_runtime(5, None, Some(bun), Utc::now())
            .await
            .unwrap();
        let params = role_params(&["app-dev"]).await;
        assert_eq!(params["runtimes"], json!({"php": ["8.5"], "bun": [bun]}));
        // The drift record compares the same set the converge sends.
        let n1_node = db::get_node("n1").await.unwrap().unwrap();
        assert_eq!(
            crate::converge::runtimes_digest(&n1_node).await.unwrap(),
            Some(
                serde_json::from_value::<orbit_proto::runtimes::NodeRuntimes>(
                    params["runtimes"].clone()
                )
                .unwrap()
                .digest()
            )
        );
        // A node without an app role is sent and compares no runtime set.
        node("n3", &[("websocket", "active")]).await;
        let n3_node = db::get_node("n3").await.unwrap().unwrap();
        let n3 = target(&n3_node);
        let params = crate::operations::converge::role_params(
            &n3,
            &["websocket".to_owned()],
            false,
            "orbit",
            None,
            "",
        )
        .await
        .unwrap();
        assert!(params.get("runtimes").is_none(), "{params}");
        assert_eq!(
            crate::converge::runtimes_digest(&n3_node).await.unwrap(),
            None
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_in_sync_gets_no_work_and_its_failed_role_becomes_active(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active"), ("database", "failed")]).await;
        report(&state, "n1", &[("websocket", true), ("database", true)]).await;
        let tool = apt_tool("jq", true).await;
        db::tools::set_failed(tool.id, "update", "tool.manager_failed", Utc::now())
            .await
            .unwrap();
        report_apt(&state, &[("jq", "1.7")]);
        // The node is offline: any request to it would fail, so success proves none was sent.
        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], "node.converge");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let n1 = &done["result"]["nodes"]["n1"];
        assert_eq!(n1["status"], "unchanged");
        assert_eq!(
            n1["unchanged"],
            json!(["role:database", "role:websocket", "tool:apt/jq"])
        );
        let roles = db::list_roles("n1").await.unwrap();
        assert!(roles.iter().all(|r| r.status == "active"), "{roles:?}");
        let tool = db::tools::get(tool.id).await.unwrap().unwrap();
        assert_eq!(tool.status, "installed");
        assert_eq!(tool.installed_version.as_deref(), Some("1.7"));
        assert!(tool.failed_operation.is_none());
        assert!(tool.error_code.is_none());
    }

    async fn apt_tool(package: &str, owned: bool) -> db::tools::Tool {
        db::tools::insert(
            &db::tools::NewTool {
                node: "n1",
                manager: "apt",
                package,
                desired_version: None,
                version_constraint: None,
                apt_repository_id: None,
                release: None,
                status: "installing",
                installed_version: None,
                owned,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    fn report_apt(state: &TestState, packages: &[(&str, &str)]) {
        let mut observed = state.node_states.latest("n1").unwrap();
        observed.tools.insert(
            "apt".into(),
            packages
                .iter()
                .map(|(p, v)| (p.to_string(), v.to_string()))
                .collect(),
        );
        state.node_states.record(observed, Utc::now());
    }

    fn with_refusing_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                orbit_proto::action::TOOL_CONVERGE => {
                    let tools = params["tools"].as_array().unwrap();
                    assert_eq!(tools.len(), 1);
                    assert_eq!(tools[0]["package"], "ripgrep");
                    assert_eq!(tools[0]["package_owned"], false);
                    Ok(json!({"tools": [{
                        "id": tools[0]["id"],
                        "status": "failed",
                        "error_code": "tool.package_already_installed",
                        "error": "ripgrep is already installed",
                    }]}))
                }
                orbit_proto::action::NODE_CONVERGE => Ok(json!({
                    "roles": {"database": {
                        "status": "failed",
                        "error_code": "role.prerequisite_conflict",
                        "error": "a prerequisite is held",
                    }}
                })),
                other => panic!("unexpected action {other}"),
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = with_refusing_agent)]
    async fn matched_records_settle_even_when_unowned_tool_work_fails(app: Application) {
        let state = state(&app).await;
        node("n1", &[("database", "failed")]).await;
        let agent = state.bus.agent().unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("n1", Utc::now())
            .await
            .unwrap();
        let owned = apt_tool("jq", true).await;
        let unowned = apt_tool("ripgrep", false).await;
        report(&state, "n1", &[("database", true)]).await;
        report_apt(&state, &[("jq", "1.7"), ("ripgrep", "14.1")]);

        let (_, reply) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error_code"], "tool.converge_failed", "{done}");
        assert_eq!(
            db::get_role("n1", "database")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert_eq!(
            db::tools::get(owned.id).await.unwrap().unwrap().status,
            "installed"
        );
        let refused = db::tools::get(unowned.id).await.unwrap().unwrap();
        assert!(!refused.owned);
        assert_eq!(
            refused.error_code.as_deref(),
            Some("tool.package_already_installed")
        );
    }

    #[laravel::test(app = with_refusing_agent)]
    async fn a_role_prerequisite_conflict_sets_the_operation_error_code(app: Application) {
        let state = state(&app).await;
        node("n1", &[("database", "active")]).await;
        let agent = state.bus.agent().unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("n1", Utc::now())
            .await
            .unwrap();
        let (_, reply) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error_code"], "role.prerequisite_conflict", "{done}");
        assert_eq!(
            db::get_role("n1", "database")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
    }

    fn with_converge_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"roles": {}})));
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    const DNS_COMMIT: &str = "4444444444444444444444444444444444444444";
    const DNS_BINARY: &[u8] = b"orbit-dns-binary";

    /// The fake GitHub's listener, bound before the Hub state so its URL can be the state's `github_api`.
    static FAKE_GITHUB: std::sync::Mutex<Vec<(String, std::net::TcpListener)>> =
        std::sync::Mutex::new(Vec::new());

    /// A Hub with a release origin, a release service and a fake GitHub that publishes one green `orbit-dns`
    /// build, and an agent that answers every order.
    fn with_dns_release() -> Application {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        FAKE_GITHUB.lock().unwrap().push((api.clone(), listener));
        let database = tempfile::tempdir().unwrap().keep().join("orbit.db");
        let database = database.to_string_lossy().into_owned();
        crate::app::testing_builder(move |state| {
            state.github_api = api.as_str().into();
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"roles": {}})));
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
        .with_config(|config, _| {
            config.set(
                orbit_hub_core::release_assets::AssetOrigin::parse("https://hub.orbit").unwrap(),
            );
        })
        .with_services(move |services| {
            let database = database.clone();
            services.singleton(move |_| {
                let database = database.clone();
                async move {
                    Ok(crate::hub_release::Service {
                        settings: crate::hub_release::Settings::from_config(
                            &database,
                            "127.0.0.1:8080",
                            3,
                        )
                        .expect("valid test release settings"),
                        source: crate::github::release::Settings::new(
                            crate::github::release::DEFAULT_REPOSITORY,
                            crate::github::release::DEFAULT_CHECK.into(),
                        )
                        .expect("valid test release source"),
                        wake: Default::default(),
                    })
                }
            });
        })
        .create()
    }

    /// Serves the fake GitHub bound by [`with_dns_release`].
    async fn serve_dns_release(github_api: &str) -> String {
        use axum::{Json, Router, routing::get, routing::post};
        use sha2::{Digest as _, Sha256};

        orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
        // Both of Orbit's servers, with the same bytes.
        let assets = ["orbit-dns", "orbit-bus"].map(|b| format!("{b}-{DNS_COMMIT}-linux-x86_64"));
        let lines = assets
            .clone()
            .map(|asset| format!("{:x}  {asset}\n", Sha256::digest(DNS_BINARY)));
        let repo = "/repos/hardimpactdev/orbit";
        let routes = Router::new()
            .route(
                &format!("{repo}/installation"),
                get(async || Json(json!({"id": 5}))),
            )
            .route(
                "/app/installations/5/access_tokens",
                post(async |Json(body): Json<Value>| {
                    Json(json!({
                        "token": "fixture",
                        "permissions": body["permissions"],
                        "expires_at": (Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                &format!("{repo}/commits"),
                get(async || Json(json!([{"sha": DNS_COMMIT, "parents": []}]))),
            )
            .route(
                &format!("{repo}/commits/{DNS_COMMIT}/check-runs"),
                get(async || {
                    Json(json!({"total_count": 1, "check_runs": [{
                        "name": crate::github::release::LINUX_CHECK,
                        "app": {"slug": "github-actions"},
                        "head_sha": DNS_COMMIT,
                        "status": "completed",
                        "conclusion": "success"
                    }]}))
                }),
            )
            .route(
                &format!("{repo}/releases/tags/builds-main"),
                get(async || Json(json!({"id": 1}))),
            )
            .route(
                &format!("{repo}/releases/1/assets"),
                get(move || {
                    let [dns, bus] = assets.clone();
                    async move {
                        Json(json!([
                            {"id": 1, "name": dns, "size": DNS_BINARY.len(), "state": "uploaded"},
                            {"id": 2, "name": format!("{dns}.sha256"), "size": 140, "state": "uploaded"},
                            {"id": 3, "name": bus, "size": DNS_BINARY.len(), "state": "uploaded"},
                            {"id": 4, "name": format!("{bus}.sha256"), "size": 140, "state": "uploaded"},
                        ]))
                    }
                }),
            )
            .route(
                &format!("{repo}/releases/assets/{{id}}"),
                get(move |axum::extract::Path(id): axum::extract::Path<usize>| {
                    // An odd ID is a binary, the even one after it its checksum.
                    let line = lines[(id - 1) / 2].clone();
                    async move {
                        if id % 2 == 1 {
                            DNS_BINARY.to_vec()
                        } else {
                            line.into_bytes()
                        }
                    }
                }),
            );
        let listener = {
            let mut bound = FAKE_GITHUB.lock().unwrap();
            let own = bound.iter().position(|(api, _)| **api == *github_api);
            bound.swap_remove(own.unwrap()).1
        };
        listener.set_nonblocking(true).unwrap();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        format!("{:x}", Sha256::digest(DNS_BINARY))
    }

    /// The VPN hub the migration adopted holds an active `dns` row but only a `vpn` mark. An agent from before `dns`
    /// (no `known_roles`) keeps converging without it; an agent that says it knows `dns` gets the role with its
    /// verified, node-bound `orbit-dns` pin.
    #[laravel::test(app = with_dns_release)]
    async fn the_adopted_hub_gets_dns_and_its_pin_once_its_agent_knows_the_role(app: Application) {
        use orbit_proto::{action, state::KnownRoles};

        let state = state(&app).await;
        let digest = serve_dns_release(&state.github_api).await;
        let agent = state.bus.agent().unwrap();
        node("hub", &[("vpn", "active"), ("dns", "active")]).await;
        db::record_seal_key("hub", &agent.seal_key("hub"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("hub", Utc::now())
            .await
            .unwrap();
        let converge = async || {
            report(&state, "hub", &[("vpn", false)]).await;
            let (status, body) = post(&state, "/api/v1/nodes/hub/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            agent
                .runs()
                .into_iter()
                .rfind(|run| run.kind == action::NODE_CONVERGE)
                .expect("a node.converge order")
                .params
        };

        // An agent from before `dns` announces nothing: `vpn` converges, `dns` stays back, and no pin is minted.
        let old = converge().await;
        assert_eq!(old["roles"], json!(["vpn"]), "{old}");
        assert!(old.get("dns").is_none(), "{old}");

        // An agent built with `dns` in its roles says so in every report.
        state.node_states.record_known_roles(
            "hub",
            KnownRoles {
                known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
                capabilities: Vec::new(),
                apple_signing_team_id: None,
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            },
        );
        let new = converge().await;
        assert_eq!(new["roles"], json!(["vpn", "dns"]), "{new}");
        assert_eq!(new["dns"]["commit"], DNS_COMMIT, "{new}");
        assert_eq!(new["dns"]["sha256"], digest, "{new}");
        let url = new["dns"]["url"].as_str().unwrap();
        assert!(
            url.starts_with(&format!(
                "https://hub.orbit/api/v1/hub/agent-assets/{DNS_COMMIT}/download?binary=orbit-dns&node=hub&"
            )),
            "{url}"
        );
    }

    /// An agent from before `bus` keeps converging without it, as one refused role fails the whole order. One that knows it
    /// gets its verified, node-bound `orbit-bus` pin and the server's config, whose key no record holds.
    #[laravel::test(app = with_dns_release)]
    async fn a_bus_node_gets_its_build_and_config_once_its_agent_knows_the_role(app: Application) {
        use orbit_proto::{action, bus_role::BusRole, state::KnownRoles};

        let state = state(&app).await;
        let digest = serve_dns_release(&state.github_api).await;
        let agent = state.bus.agent().unwrap();
        node("center", &[("database", "active"), ("bus", "active")]).await;
        db::access::set_address("center", Some("10.44.0.9"))
            .await
            .unwrap();
        db::record_seal_key("center", &agent.seal_key("center"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("center", Utc::now())
            .await
            .unwrap();
        let converge = async || {
            report(&state, "center", &[("database", false)]).await;
            let (status, body) = post(&state, "/api/v1/nodes/center/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            assert!(!done.to_string().contains("PRIVATE KEY"));
            let mut runs = agent.runs().into_iter();
            runs.rfind(|run| run.kind == action::NODE_CONVERGE)
                .expect("a node.converge order")
                .params
        };
        let old = converge().await;
        assert_eq!(old["roles"], json!(["database"]), "{old}");
        assert!(old.get("bus").is_none(), "{old}");
        // It still gets the ports it needs.
        assert_eq!(old["transport_ports"]["nats"], 4222);
        assert_eq!(old["transport_ports"]["agent_nats"], 4222);

        let known = KnownRoles {
            known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
            ..KnownRoles::default()
        };
        state.node_states.record_known_roles("center", known);
        let new = converge().await;
        assert_eq!(new["roles"], json!(["database", "bus"]), "{new}");
        assert_eq!(new["transport_ports"]["bus"], 4470);
        let bus: BusRole = serde_json::from_value(new["bus"].clone()).unwrap();
        assert_eq!(bus.server.listen.to_string(), "10.44.0.9:4470");
        assert!(bus.server.key.0.contains("PRIVATE KEY"));
        let release = bus.release.unwrap();
        assert_eq!(
            (release.commit.as_str(), release.sha256),
            (DNS_COMMIT, digest)
        );
        assert!(release.url.contains("?binary=orbit-bus&node=center&"));
    }

    /// The node a server's pin names downloads the build while it holds the role. The target of a bus relocation has no
    /// row yet, so the running relocation stands for one. Nobody else gets the build.
    #[laravel::test(app = with_dns_release)]
    async fn a_server_build_goes_to_its_roles_holder_and_to_the_target_of_a_bus_move(
        app: Application,
    ) {
        use laravel::testing::MakesHttpRequests as _;
        use orbit_proto::server_binary::Server;

        let state = state(&app).await;
        serve_dns_release(&state.github_api).await;
        for (name, address) in [("src", "10.44.0.2"), ("dst", "10.44.0.5")] {
            node(name, &[]).await;
            db::access::set_address(name, Some(address)).await.unwrap();
        }
        let paths = async |server| {
            let pin = crate::operations::converge::server_pin(&state, server, "dst")
                .await
                .unwrap();
            pin.url
                .strip_prefix("https://hub.orbit")
                .unwrap()
                .to_owned()
        };
        let (dns, bus) = (paths(Server::Dns).await, paths(Server::Bus).await);
        let get = async |path: &str, ip: &str| {
            let ip: std::net::IpAddr = ip.parse().unwrap();
            app.get(path).with_ip(ip).await
        };
        for path in [&dns, &bus] {
            get(path, "10.44.0.5").await.assert_status(403);
        }

        // Only a running relocation of the bus itself stands for the row.
        let input = json!({"role": "bus", "from": "src"});
        crate::operations::record("dst", "node.role_relocate", input)
            .await
            .unwrap();
        get(&bus, "10.44.0.5").await.assert_status(200);
        get(&bus, "10.44.0.2").await.assert_status(403);
        get(&dns, "10.44.0.5").await.assert_status(403);
        for change in [
            "UPDATE operations SET params = json_set(params, '$.role', 'dns')",
            "UPDATE operations SET params = json_set(params, '$.role', 'bus'), status = 'failed'",
        ] {
            db::sql(change).unwrap().update().await.unwrap();
            get(&bus, "10.44.0.5").await.assert_status(403);
        }

        db::set_role("dst", "bus", "active", Utc::now())
            .await
            .unwrap();
        get(&bus, "10.44.0.5").await.assert_status(200);
        // A grant for one binary opens no other.
        let forged = bus.replace("binary=orbit-bus", "binary=orbit-dns");
        db::set_role("dst", "dns", "active", Utc::now())
            .await
            .unwrap();
        get(&forged, "10.44.0.5").await.assert_status(403);
        get(&dns, "10.44.0.5").await.assert_status(200);
    }

    #[laravel::test(app = with_converge_agent)]
    async fn changed_ports_send_node_configuration_without_reapplying_roles(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        node("n1", &[("hub", "active")]).await;
        let agent = state.bus.agent().unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("n1", Utc::now())
            .await
            .unwrap();
        report(&state, "n1", &[("hub", true)]).await;
        let mut observed = state.node_states.latest("n1").unwrap();
        observed
            .firewall
            .as_mut()
            .unwrap()
            .transport_ports
            .as_mut()
            .unwrap()
            .agent_nats = NonZeroU16::new(4422).unwrap();
        state.node_states.record(observed, Utc::now());

        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, action::NODE_CONVERGE);
        assert_eq!(runs[0].params["roles"], json!([]));
        assert_eq!(
            runs[0].params["transport_ports"],
            json!(state.firewall_ports.transport())
        );
    }

    /// The node applied more than this Hub, restored from a backup, ever sent. Only an operator's converge replaces it.
    #[laravel::test(app = with_converge_agent)]
    async fn only_a_converge_an_operator_starts_replaces_a_conflicting_firewall(app: Application) {
        use orbit_hub_core::firewall::fake;
        let state = state(&app).await;
        node("n1", &[]).await;
        let agent = state.bus.agent().unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("n1", Utc::now())
            .await
            .unwrap();
        let ports = state.firewall_ports.transport();
        let ahead = orbit_proto::firewall::Snapshot::new(9, Vec::new(), ports, Vec::new());
        let held = fake::Node {
            held: Some(ahead.clone()),
            ..Default::default()
        };
        agent.keep_firewall("n1", held);
        fake::announce(&state, "n1");
        state
            .node_states
            .record(fake::report(&state, "n1"), Utc::now());
        let applied = || agent.firewall("n1", |firewall| firewall.applied().unwrap());

        let automatic =
            crate::api::transaction(async || super::admit_node(&state, "n1", None, false).await)
                .await
                .unwrap();
        let id = automatic.operation.id.to_string();
        automatic.start(&state);
        let done = finished(&state, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converges = || {
            let mut runs = agent.runs();
            runs.retain(|run| run.kind == orbit_proto::action::NODE_CONVERGE);
            runs
        };
        assert!(converges()[0].params.get("firewall_snapshot").is_none());
        // Nor does the node take it for a request to try what this Hub did not confirm.
        assert!(
            converges()[0]
                .params
                .get(orbit_proto::firewall::confirm::RETRY_PARAM)
                .is_none()
        );
        assert_eq!(applied(), ahead.applied());

        let (_, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(converges()[1].params["firewall_snapshot"]["revision"], 10);
        assert_eq!(
            converges()[1].params[orbit_proto::firewall::confirm::RETRY_PARAM],
            true
        );
        assert_eq!(applied().revision, 10);
        let record = db::get_node("n1").await.unwrap().unwrap();
        assert_eq!(record.firewall.wanted, Some(applied()));
    }

    #[laravel::test(app = with_converge_agent)]
    async fn remote_control_converges_only_settings_on_a_managed_mac(app: Application) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("mini", &[]).await;
        db::node_settings::set_platform("mini", "macos")
            .await
            .unwrap();
        db::record_seal_key("mini", &agent.seal_key("mini"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("mini", Utc::now())
            .await
            .unwrap();
        db::vpn::set_wireguard_ip("mini", Some("10.44.0.9".parse().unwrap()))
            .await
            .unwrap();
        report(&state, "mini", &[]).await;
        for (index, enabled) in [true, true, false].into_iter().enumerate() {
            let settings = orbit_proto::RoleSettings {
                remote_control: Some(enabled),
                ..Default::default()
            };
            db::node_settings::set_settings("mini", &settings)
                .await
                .unwrap();
            let (status, body) = post(&state, "/api/v1/nodes/mini/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            let runs = agent.runs();
            assert_eq!(runs.len(), [1, 1, 2][index]);
            let order = runs.last().unwrap();
            assert_eq!(order.kind, orbit_proto::action::NODE_CONVERGE);
            let mut expected = json!({
                "roles": [], "full": false, "settings": settings,
                "transport_ports": state.firewall_ports.transport(),
                "hub_public_key": db::hub_key::public_key().await.unwrap(),
            });
            if enabled {
                expected["host_identity"] = json!({
                    "target": {"node":"mini","wireguard_ip":"10.44.0.9","wireguard_network":"10.44.0.0/24"},
                    "hub_key": state.nats_keys.remote_control_public_key(),
                });
            }
            assert_eq!(order.params, expected);
            let mut observed = state.node_states.latest("mini").unwrap();
            observed.role_settings = Some(settings.digest());
            observed.observed_at = Utc::now();
            state.node_states.record(observed, Utc::now());
        }
    }

    /// A Hub whose Mac installs each Tool at its pin, or at some version when it has none. It takes or refuses a
    /// settings order by the rules the Mac's own agent uses ([`orbit_proto::host_link`]).
    fn with_tool_agent() -> Application {
        crate::app::testing_with(|state| tool_agent(state, true, true))
    }

    /// As [`with_tool_agent`], on Macs whose Screen setup fails.
    fn with_failing_screen() -> Application {
        crate::app::testing_with(|state| tool_agent(state, false, true))
    }

    /// As [`with_tool_agent`], on Macs whose Orbit user is not logged in.
    fn with_logged_out_macs() -> Application {
        crate::app::testing_with(|state| tool_agent(state, true, false))
    }

    fn tool_agent(state: &mut crate::AppState, screen_works: bool, logged_in: bool) {
        let agent = crate::bus::fake::Agent::new_with_node(move |node, kind, params| {
            use orbit_proto::{ActionError, host_link};
            let accepted = match kind {
                // The provider CLIs alone leave Screen as it is.
                orbit_proto::action::NODE_CONVERGE if params.get("settings").is_none() => {
                    params.get("provider_clis").is_some()
                }
                orbit_proto::action::NODE_CONVERGE => host_link::screen_order(
                    node,
                    &serde_json::from_value(params["settings"].clone()).unwrap(),
                    params
                        .get("host_identity")
                        .map(|id| serde_json::from_value(id.clone()).unwrap()),
                )
                .is_ok_and(|_| screen_works),
                orbit_proto::action::DEVICES_CONVERGE => {
                    serde_json::from_value::<host_link::DevicesOrder>(params.clone())
                        .is_ok_and(|order| order.is_for(node))
                }
                _ => true,
            };
            if !accepted {
                return Err(ActionError::coded("setup_failed", "the Mac refused it"));
            }
            let tools: Vec<Value> = params["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|tool| {
                    if !logged_in && tool["devices"] == true {
                        return json!({"id": tool["id"], "status": "waiting"});
                    }
                    let version = tool["desired_version"].as_str().unwrap_or("25.2.1");
                    json!({"id": tool["id"], "status": "installed", "installed_version": version})
                })
                .collect();
            Ok(match kind {
                orbit_proto::action::TOOL_CONVERGE => {
                    json!({"repositories": [], "tools": tools})
                }
                orbit_proto::action::TOOL_INSTALL => {
                    // Without a version, npm's newest is the one this Hub pins.
                    let pin = orbit_proto::tool_pins::DEVICE_TOOLS
                        .iter()
                        .find(|t| params["package"] == t.package)
                        .and_then(|t| t.version);
                    let version = params["desired_version"].as_str().or(pin);
                    let version = version.unwrap_or("25.2.1");
                    json!({"status": "installed", "installed_version": version})
                }
                _ => json!({"roles": {}}),
            })
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    }

    async fn managed_mac(state: &TestState, name: &str, ip: &str) {
        let agent = state.bus.agent().unwrap();
        node(name, &[]).await;
        db::node_settings::set_platform(name, "macos")
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        db::vpn::set_wireguard_ip(name, Some(ip.parse().unwrap()))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, Utc::now())
            .await
            .unwrap();
        report(state, name, &[]).await;
    }

    /// `name`'s agent carries out `devices.converge`.
    fn applies_devices(state: &TestState, name: &str) {
        state.node_states.record_known_roles(
            name,
            orbit_proto::state::KnownRoles {
                capabilities: vec![orbit_proto::DEVICES_CONVERGE_CAPABILITY.into()],
                ..Default::default()
            },
        );
    }

    /// The Mac `name` reports that it applied what the Hub wants of it now.
    async fn reports_applied(state: &TestState, name: &str) {
        let node = db::get_node(name).await.unwrap().unwrap();
        let mut observed = state.node_states.latest(name).unwrap();
        observed.role_settings = Some(node.settings.digest());
        let order = state.nats_keys.devices_order(&node);
        observed.device_settings = order.map(|order| order.digest());
        observed.observed_at = Utc::now();
        state.node_states.record(observed, Utc::now());
    }

    /// `node`'s orders once the Hub sent `count` and no Operation on it runs any more.
    async fn settled_orders(
        state: &TestState,
        node: &str,
        count: usize,
    ) -> Vec<crate::bus::fake::Run> {
        let agent = state.bus.agent().unwrap();
        for _ in 0..100 {
            let runs: Vec<_> = agent
                .runs()
                .into_iter()
                .filter(|run| run.node == node)
                .collect();
            if runs.len() >= count && !db::has_running_node_operation(node).await.unwrap() {
                assert_eq!(runs.len(), count, "{node} got more orders than expected");
                return runs;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{node} never settled after {count} orders");
    }

    /// `node`'s Tool records besides the agent Tool every node has.
    async fn device_tools(node: &str) -> Vec<db::tools::Tool> {
        let mut tools = db::tools::list(node).await.unwrap();
        tools.retain(|tool| !tool.is_core());
        tools
    }

    async fn switch(state: &TestState, node: &str, settings: Value) {
        let uri = format!("/api/v1/nodes/{node}/settings");
        let (status, body) = call(state, Method::PATCH, &uri, Some(settings)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// The Tools of a `tool.converge` order as `[manager, package, desired_version]`.
    fn sent_tools(run: &crate::bus::fake::Run) -> Vec<Value> {
        assert_eq!(run.kind, orbit_proto::action::TOOL_CONVERGE);
        let tools = run.params["tools"].as_array().unwrap().iter();
        tools
            .map(|t| json!([t["manager"], t["package"], t["desired_version"]]))
            .collect()
    }

    fn device_tools_in_order() -> Vec<Value> {
        orbit_proto::tool_pins::DEVICE_TOOLS
            .iter()
            .map(|t| json!([t.manager, t.package, t.version]))
            .collect()
    }

    #[laravel::test(app = with_tool_agent)]
    async fn devices_switch_sends_settings_then_ordered_tools_to_that_mac_only(app: Application) {
        use orbit_proto::{action, tool_pins::DEVICE_TOOLS};
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        managed_mac(&state, "studio", "10.44.0.10").await;
        for name in ["mini", "studio"] {
            applies_devices(&state, name);
        }
        switch(&state, "studio", json!({"remote_control": true})).await;
        switch(&state, "mini", json!({"devices": true})).await;

        let screen = settled_orders(&state, "studio", 1).await;
        assert_eq!(screen[0].kind, action::NODE_CONVERGE);
        assert!(screen[0].params["host_identity"].is_object());
        assert_eq!(device_tools("studio").await, []);

        // Simulators alone never touch the screen.
        let orders = settled_orders(&state, "mini", 2).await;
        assert_eq!(orders[0].kind, action::DEVICES_CONVERGE);
        assert_eq!(
            orders[0].params["settings"],
            json!({"enabled": true, "allow_agents": false})
        );
        assert_eq!(
            orders[0].params["identity"]["target"]["wireguard_ip"],
            "10.44.0.9"
        );
        assert_eq!(sent_tools(&orders[1]), device_tools_in_order());
        let recorded = device_tools("mini").await;
        assert_eq!(recorded.len(), DEVICE_TOOLS.len());
        for tool in recorded {
            assert_eq!(tool.status, "installed");
            assert!(tool.owned);
            // Nightly maintenance leaves the exact versions alone.
            assert_eq!(tool.pinned, tool.desired_version.is_some());
        }

        // Off reaches the Mac without another Tool order.
        switch(&state, "mini", json!({"devices": false})).await;
        let orders = settled_orders(&state, "mini", 3).await;
        assert_eq!(orders[2].kind, action::DEVICES_CONVERGE);
        assert_eq!(
            orders[2].params,
            json!({"settings": {"enabled": false, "allow_agents": false}})
        );
    }

    /// A Mac whose Orbit user is not logged in postpones its device Tools and installs them itself after the login. The
    /// Hub keeps nothing pending meanwhile and adopts them from the report, without another order.
    #[laravel::test(app = with_logged_out_macs)]
    async fn devices_tools_postponed_until_the_login_are_adopted_from_the_report(app: Application) {
        use orbit_proto::{
            state::{DevicePlatformStatus as Status, NodeDevices},
            tool_pins::DEVICE_TOOLS,
        };
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        let [node, engine, driver] = DEVICE_TOOLS;
        let older = db::tools::insert(
            &db::tools::NewTool {
                node: "mini",
                manager: engine.manager,
                package: engine.package,
                desired_version: Some("0.0.1"),
                version_constraint: None,
                apt_repository_id: None,
                release: None,
                status: "installed",
                installed_version: Some("0.0.1"),
                owned: true,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::tools::adopt(older.id, Some("0.0.1"), None, "0.0.1", Utc::now())
            .await
            .unwrap();

        switch(&state, "mini", json!({"devices": true})).await;
        let orders = settled_orders(&state, "mini", 2).await;
        assert_eq!(sent_tools(&orders[1]), device_tools_in_order());
        assert_eq!(orders[1].params["tools"][0]["devices"], true);
        let kept = device_tools("mini").await;
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(
            (kept[0].id, kept[0].status.as_str()),
            (older.id, "installed")
        );
        assert_eq!(kept[0].installed_version.as_deref(), Some("0.0.1"));

        let mut observed = state.node_states.latest("mini").unwrap();
        let record = db::get_node("mini").await.unwrap().unwrap();
        let order = state.nats_keys.devices_order(&record).unwrap();
        observed.device_settings = Some(order.digest());
        let mut report = async |ios, android| {
            observed.observed_at = Utc::now();
            observed.devices = Some(NodeDevices {
                ios: Some(ios),
                android: Some(android),
            });
            crate::presence::test_report(&state, observed.clone(), observed.observed_at)
                .await
                .unwrap();
            // The Mac installs before its next report.
            for tool in [node, engine, driver] {
                let version = tool.version.unwrap_or("25.2.1");
                let packages = observed.tools.entry(tool.manager.into()).or_default();
                packages.insert(tool.package.into(), version.into());
            }
        };
        report(Status::Starting, Status::Starting).await;
        report(Status::Ready, Status::AndroidSdkMissing).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while device_tools("mini").await.len() < DEVICE_TOOLS.len() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Hub adopts the Tools");
        settled_orders(&state, "mini", 2).await;
        for tool in device_tools("mini").await {
            let wanted = DEVICE_TOOLS.iter().find(|t| t.package == tool.package);
            assert!(crate::converge::device_tool_recorded(
                wanted.unwrap(),
                &tool
            ));
        }
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 2).await;
    }

    /// Naming roles, even none, keeps a converge off the Tools, also with `full`. The device settings still go.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_tools_stay_out_of_a_host_only_converge(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        let on = orbit_proto::RoleSettings {
            devices: Some(true),
            ..Default::default()
        };
        db::node_settings::set_settings("mini", &on).await.unwrap();
        let converge = async |body: Value| {
            let (status, reply) =
                post(&state, "/api/v1/nodes/mini/converge", Some(body.clone())).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{body}: {done}");
            done
        };

        for (count, body) in [
            (1, json!({"roles": []})),
            (2, json!({"roles": [], "full": true})),
        ] {
            converge(body).await;
            let orders = settled_orders(&state, "mini", count).await;
            assert_eq!(orders[count - 1].kind, action::DEVICES_CONVERGE);
            assert_eq!(device_tools("mini").await, []);
        }
        // Without the scope the same Mac gets them.
        reports_applied(&state, "mini").await;
        converge(json!({})).await;
        let orders = settled_orders(&state, "mini", 3).await;
        assert_eq!(sent_tools(&orders[2]), device_tools_in_order());
    }

    /// Off, the Tools only the devices asked for rest: whatever their status, nothing sends them until a caller asks for
    /// one. The Mac's other Tools converge as before.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_tools_rest_while_simulators_are_off(app: Application) {
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        let own = db::tools::insert(
            &db::tools::NewTool {
                node: "mini",
                manager: "brew",
                package: "jq",
                desired_version: None,
                version_constraint: None,
                apt_repository_id: None,
                release: None,
                status: "installed",
                installed_version: Some("1.8.1"),
                owned: true,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        switch(&state, "mini", json!({"devices": true})).await;
        settled_orders(&state, "mini", 2).await;
        reports_applied(&state, "mini").await;
        switch(&state, "mini", json!({"devices": false})).await;
        settled_orders(&state, "mini", 3).await;
        reports_applied(&state, "mini").await;
        let find = async |package: &str| {
            let tools = device_tools("mini").await;
            tools.into_iter().find(|t| t.package == package).unwrap()
        };
        // A setup that failed is no more wanted than one that worked.
        let failed = find("agent-device").await;
        db::tools::set_failed(failed.id, "install", "tool.manager_failed", Utc::now())
            .await
            .unwrap();
        let run = async |uri: &str, body: Option<Value>| {
            let (status, reply) = post(&state, uri, body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{uri}: {reply}");
            finished(&state, reply["data"]["id"].as_str().unwrap()).await
        };
        let converge = "/api/v1/nodes/mini/tools/converge";

        run(converge, None).await;
        let orders = settled_orders(&state, "mini", 4).await;
        assert_eq!(sent_tools(&orders[3]), [json!(["brew", "jq", null])]);
        // The software and its records stay.
        assert_eq!(find("node").await.status, "installed");

        let named = Some(json!({"tool_ids": [own.id, failed.id]}));
        let (status, reply) = post(&state, converge, named).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply["error"]["code"], "tool.scope_invalid", "{reply}");

        // Nightly maintenance updates the same Tools and no other.
        run("/api/v1/nodes/mini/maintenance/run", None).await;
        let uri = "/api/v1/nodes/mini/maintenance/receipts";
        let (_, receipts) = call(&state, Method::GET, uri, None).await;
        let items = receipts["data"][0]["items"].as_array().unwrap().iter();
        let packages: Vec<_> = items
            .map(|item| item["package"].as_str().unwrap())
            .collect();
        assert!(packages.contains(&"jq"), "{receipts}");
        for wanted in orbit_proto::tool_pins::DEVICE_TOOLS {
            assert!(!packages.contains(&wanted.package), "{receipts}");
        }

        // Asked for on its own, Node outlives the switch.
        let node = json!({"node": "mini", "manager": "brew", "package": "node"});
        run("/api/v1/tools", Some(node)).await;
        run(converge, None).await;
        let orders = state.bus.agent().unwrap().runs();
        assert_eq!(
            sent_tools(orders.last().unwrap()),
            [json!(["brew", "jq", null]), json!(["brew", "node", null])]
        );
    }

    /// The first Simulators switch on a Mac nobody configured, whose agent knows no device order yet: it gets nothing it
    /// would refuse, and every Tool.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_first_enabled_on_an_untouched_mac_still_sends_its_tools(app: Application) {
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        switch(&state, "mini", json!({"devices": true})).await;
        let orders = settled_orders(&state, "mini", 1).await;
        assert_eq!(sent_tools(&orders[0]), device_tools_in_order());
        let settings = db::get_node("mini").await.unwrap().unwrap().settings;
        assert_eq!(settings.remote_control, None);
        // Nothing is left for the next return, and its later agent gets the settings.
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 1).await;
        applies_devices(&state, "mini");
        super::converge_pending_mac(&state, "mini").await.unwrap();
        let orders = settled_orders(&state, "mini", 2).await;
        assert_eq!(orders[1].kind, orbit_proto::action::DEVICES_CONVERGE);
    }

    /// Every `node.converge` sets Screen up again and ends its viewer, so a device change sends none.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_agents_off_keeps_a_live_screen_viewer(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        switch(
            &state,
            "mini",
            json!({"remote_control": true, "devices": true, "devices_allow_agents": true}),
        )
        .await;
        let kinds = |orders: &[crate::bus::fake::Run]| -> Vec<String> {
            orders.iter().map(|run| run.kind.clone()).collect()
        };
        let orders = settled_orders(&state, "mini", 3).await;
        assert_eq!(
            kinds(&orders),
            [
                action::NODE_CONVERGE,
                action::DEVICES_CONVERGE,
                action::TOOL_CONVERGE
            ]
        );
        // The Mac applied both, and a viewer connects to its screen.
        reports_applied(&state, "mini").await;

        switch(&state, "mini", json!({"devices_allow_agents": false})).await;
        let orders = settled_orders(&state, "mini", 4).await;
        assert_eq!(orders[3].kind, action::DEVICES_CONVERGE);
        assert_eq!(
            orders[3].params["settings"],
            json!({"enabled": true, "allow_agents": false})
        );
    }

    /// A Mac that lacks only the approved provider CLIs gets them without settings, so its Screen viewer stays and its
    /// devices get no order.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_and_screen_stay_as_they_are_when_only_provider_clis_differ(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        switch(
            &state,
            "mini",
            json!({"remote_control": true, "devices": true}),
        )
        .await;
        settled_orders(&state, "mini", 3).await;
        reports_applied(&state, "mini").await;
        let mut observed = state.node_states.latest("mini").unwrap();
        observed.provider_clis = Some(orbit_proto::provider_cli::Report::default());
        observed.observed_at = Utc::now();
        state.node_states.record(observed, Utc::now());

        let host_work = Some(json!({"roles": []}));
        let (status, body) = post(&state, "/api/v1/nodes/mini/converge", host_work).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let orders = settled_orders(&state, "mini", 4).await;
        assert_eq!(orders[3].kind, action::NODE_CONVERGE);
        assert!(orders[3].params.get("settings").is_none());
        assert!(orders[3].params.get("host_identity").is_none());
        assert_eq!(
            orders[3].params["provider_clis"],
            json!(orbit_proto::provider_cli::ApprovedSet::core().without_linux_arm64())
        );
    }

    /// A new WireGuard address with the same switches moves the device relay, at once or when the Mac returns, and never
    /// sets Screen up again.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_follow_a_new_address_without_a_switch(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        switch(
            &state,
            "mini",
            json!({"remote_control": true, "devices": true}),
        )
        .await;
        settled_orders(&state, "mini", 3).await;
        reports_applied(&state, "mini").await;
        let readdress = async |address: &str| {
            let body = Some(json!({"wireguard_ip": address}));
            let (status, reply) = call(&state, Method::PATCH, "/api/v1/nodes/mini", body).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
        };
        let moved = |run: &crate::bus::fake::Run, address: &str| {
            assert_eq!(run.kind, action::DEVICES_CONVERGE);
            assert_eq!(run.params["settings"]["enabled"], true);
            assert_eq!(run.params["identity"]["target"]["wireguard_ip"], address);
        };

        readdress("10.44.0.19").await;
        moved(&settled_orders(&state, "mini", 4).await[3], "10.44.0.19");
        reports_applied(&state, "mini").await;

        crate::presence::test_go_offline(&state, "mini", Utc::now()).await;
        readdress("10.44.0.29").await;
        tokio::time::sleep(super::MAC_BUSY_RETRY * 3).await;
        settled_orders(&state, "mini", 4).await;
        crate::presence::test_come_online(&state, "mini", Utc::now())
            .await
            .unwrap();
        moved(&settled_orders(&state, "mini", 5).await[4], "10.44.0.29");
        // Applied: the next return asks for nothing.
        reports_applied(&state, "mini").await;
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 5).await;
    }

    /// A Mac that cannot set its screen up still gets its devices, and the Operation still says what failed.
    #[laravel::test(app = with_failing_screen)]
    async fn devices_converge_although_screen_setup_fails(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        let on = orbit_proto::RoleSettings {
            remote_control: Some(true),
            devices: Some(true),
            ..Default::default()
        };
        db::node_settings::set_settings("mini", &on).await.unwrap();
        let (status, body) = post(&state, "/api/v1/nodes/mini/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        let orders = settled_orders(&state, "mini", 3).await;
        assert_eq!(orders[1].kind, action::DEVICES_CONVERGE);
        assert_eq!(sent_tools(&orders[2]), device_tools_in_order());
    }

    /// Off while the converge that turns Simulators on is still under way: the last report already says off, yet the Mac
    /// is about to hear on, so it needs one more order. It installs nothing for the switch that is off again.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_switched_off_during_a_converge_still_reaches_the_mac(app: Application) {
        use orbit_proto::{RoleSettings, action};
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        let node = db::get_node("mini").await.unwrap().unwrap();
        let holds = |devices: bool| {
            let mut observed = state.node_states.latest("mini").unwrap();
            let settings = RoleSettings {
                devices: Some(devices),
                ..Default::default()
            };
            let order = state.nats_keys.devices_order(&db::Node {
                settings,
                ..node.clone()
            });
            observed.device_settings = order.map(|order| order.digest());
            observed.observed_at = Utc::now();
            state.node_states.record(observed, Utc::now());
        };
        holds(false);
        let agent = state.bus.agent().unwrap();
        agent.hold_kind(action::DEVICES_CONVERGE);
        switch(&state, "mini", json!({"devices": true})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while agent.runs().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the Mac is told on");
        switch(&state, "mini", json!({"devices": false})).await;
        // Long enough for a check that did not wait for the converge to give up.
        tokio::time::sleep(super::MAC_BUSY_RETRY * 3).await;
        assert_eq!(agent.runs().len(), 1);
        holds(true);
        state.bus.release_held();

        let orders = settled_orders(&state, "mini", 2).await;
        assert_eq!(orders[0].params["settings"]["enabled"], true);
        assert_eq!(orders[1].kind, action::DEVICES_CONVERGE);
        assert_eq!(orders[1].params["settings"]["enabled"], false);
        assert_eq!(device_tools("mini").await, [], "no install stays pending");
    }

    /// A first Node install queued behind a Screen-only converge is another caller's: the converge leaves its record, and
    /// it runs under its own Tool ID.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_off_keeps_a_queued_node_install_of_another_caller(app: Application) {
        use orbit_proto::action;
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        let agent = state.bus.agent().unwrap();
        let install = async |package: &str| {
            let body = json!({"node": "mini", "manager": "brew", "package": package});
            let (status, reply) = post(&state, "/api/v1/tools", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            reply["data"]["id"].as_str().unwrap().to_owned()
        };
        // Ongoing work holds the Mac, the converge waits behind it and the Node install behind both.
        agent.hold_kind(action::TOOL_INSTALL);
        install("jq").await;
        agent.wait_for_held_receipt().await;
        switch(&state, "mini", json!({"remote_control": true})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !db::has_running_node_operation("mini").await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the converge queues");
        let queued = install("node").await;
        let recorded = db::tools::find("mini", "brew", "node")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recorded.status, "installing");
        assert_eq!(agent.runs().len(), 1, "both wait");

        state.bus.release_held();
        let done = finished(&state, &queued).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let kinds: Vec<_> = agent.runs().into_iter().map(|run| run.kind).collect();
        assert_eq!(
            kinds,
            [
                action::TOOL_INSTALL,
                action::NODE_CONVERGE,
                action::TOOL_INSTALL
            ]
        );
        assert_eq!(agent.runs()[2].params["id"], recorded.id);
        let node = db::tools::find("mini", "brew", "node")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (node.id, node.status.as_str()),
            (recorded.id, "installed"),
            "{node:?}"
        );
    }

    /// The Tool orders after `package` was queued behind the converge that turns Simulators on, once `count` settled, as
    /// kind and `[id, package, desired_version]` of each Tool. Also answers the queued Tool's ID. With `applied`, the Mac
    /// reports the settings and its platforms, so nothing but the Tools can need another converge.
    async fn orders_with_a_queued_install(
        state: &TestState,
        manager: &str,
        package: &str,
        version: Option<&str>,
        applied: bool,
        count: usize,
    ) -> (i64, Vec<(String, Vec<Value>)>) {
        use orbit_proto::action;
        managed_mac(state, "mini", "10.44.0.9").await;
        applies_devices(state, "mini");
        let agent = state.bus.agent().unwrap();
        let install = async |body: Value| {
            let (status, reply) = post(state, "/api/v1/tools", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            reply["data"]["id"].as_str().unwrap().to_owned()
        };
        agent.hold_kind(action::TOOL_INSTALL);
        install(json!({"node": "mini", "manager": "brew", "package": "jq"})).await;
        agent.wait_for_held_receipt().await;
        switch(state, "mini", json!({"devices": true})).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !db::has_running_node_operation("mini").await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the converge queues");
        let queued = install(json!({
            "node": "mini", "manager": manager, "package": package, "desired_version": version
        }))
        .await;
        let id = db::tools::find("mini", manager, package)
            .await
            .unwrap()
            .unwrap()
            .id;
        if applied {
            reports_applied(state, "mini").await;
        }
        state.bus.release_held();
        let done = finished(state, &queued).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let entry = |t: &Value| json!([t["id"], t["package"], t["desired_version"]]);
        for _ in 0..100 {
            let orders: Vec<_> = agent
                .runs()
                .into_iter()
                .filter_map(|run| match run.kind.as_str() {
                    action::TOOL_INSTALL => Some((run.kind, vec![entry(&run.params)])),
                    action::TOOL_CONVERGE => {
                        let tools = run.params["tools"].as_array().unwrap();
                        let tools = tools.iter().map(entry).collect();
                        Some((run.kind, tools))
                    }
                    _ => None,
                })
                // The work that held the queue.
                .skip(1)
                .collect();
            if orders.len() >= count && !db::has_running_node_operation("mini").await.unwrap() {
                assert_eq!(orders.len(), count, "{orders:?}");
                return (id, orders);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the Mac got {:?}", agent.runs());
    }

    /// Another caller's queued exact version is sent as asked, under its own Tool ID. The pin comes back afterwards.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_keep_a_queued_exact_install_then_restore_the_pin(app: Application) {
        use orbit_proto::{action, tool_pins::DEVICE_TOOLS};
        let state = state(&app).await;
        let [node, engine, driver] = DEVICE_TOOLS;
        let (id, orders) = orders_with_a_queued_install(
            &state,
            driver.manager,
            driver.package,
            Some("0.21.35"),
            false,
            3,
        )
        .await;
        let recorded = device_tools("mini").await;
        let id_of = |package: &str| recorded.iter().find(|t| t.package == package).unwrap().id;
        assert_eq!(
            orders,
            [
                (
                    action::TOOL_CONVERGE.to_owned(),
                    vec![
                        json!([id_of(node.package), node.package, null]),
                        json!([id_of(engine.package), engine.package, engine.version]),
                    ]
                ),
                (
                    action::TOOL_INSTALL.to_owned(),
                    vec![json!([id, driver.package, "0.21.35"])]
                ),
                (
                    action::TOOL_CONVERGE.to_owned(),
                    vec![json!([id, driver.package, driver.version])]
                ),
            ]
        );
        let restored = recorded.iter().find(|t| t.id == id).unwrap();
        assert_eq!(restored.installed_version.as_deref(), driver.version);
        assert!(restored.pinned);
    }

    /// A queued install that lands on the wanted version by itself still gets the pin recorded, without another install.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_adopt_a_queued_install_that_returns_the_wanted_version(app: Application) {
        use orbit_proto::{action, tool_pins::DEVICE_TOOLS};
        let state = state(&app).await;
        let [_, _, driver] = DEVICE_TOOLS;
        let (id, orders) =
            orders_with_a_queued_install(&state, driver.manager, driver.package, None, true, 2)
                .await;
        assert_eq!(
            orders[1],
            (
                action::TOOL_INSTALL.to_owned(),
                vec![json!([id, driver.package, null])]
            )
        );
        let settled = async || {
            db::tools::find("mini", driver.manager, driver.package)
                .await
                .unwrap()
                .unwrap()
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !settled().await.pinned || db::has_running_node_operation("mini").await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the pin is recorded");
        let tool = settled().await;
        assert_eq!((tool.id, tool.status.as_str()), (id, "installed"));
        assert_eq!(tool.desired_version.as_deref(), driver.version);
        assert_eq!(tool.installed_version.as_deref(), driver.version);
        let runs = state.bus.agent().unwrap().runs();
        let tool_orders = runs
            .iter()
            .filter(|run| {
                matches!(
                    run.kind.as_str(),
                    action::TOOL_INSTALL | action::TOOL_CONVERGE
                )
            })
            .count();
        // The work that held the queue, the converge's own Tools and the queued install: nothing for the adoption.
        assert_eq!(tool_orders, 3, "{runs:?}");
        // Nothing is left to do.
        super::converge_pending_mac(&state, "mini").await.unwrap();
        assert!(!db::has_running_node_operation("mini").await.unwrap());
    }

    /// The npm Tools install through Node, so they wait for the Node another caller queued.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_npm_tools_wait_for_a_queued_node_install(app: Application) {
        use orbit_proto::{action, tool_pins::DEVICE_TOOLS};
        let state = state(&app).await;
        let [node, engine, driver] = DEVICE_TOOLS;
        let (id, orders) =
            orders_with_a_queued_install(&state, node.manager, node.package, None, false, 2).await;
        assert_eq!(
            orders[0],
            (
                action::TOOL_INSTALL.to_owned(),
                vec![json!([id, node.package, null])]
            )
        );
        let (kind, sent) = &orders[1];
        assert_eq!(kind, action::TOOL_CONVERGE);
        let sent: Vec<_> = sent.iter().map(|t| [t[1].clone(), t[2].clone()]).collect();
        assert_eq!(
            sent,
            [
                [json!(engine.package), json!(engine.version)],
                [json!(driver.package), json!(driver.version)],
            ]
        );
    }

    /// A converge that claimed its Tools, was interrupted and resumes with Simulators off takes back its own records only.
    #[laravel::test(app = with_tool_agent)]
    async fn devices_off_after_an_interrupted_claim_releases_only_its_own_tools(app: Application) {
        use crate::operations::{self, kind, tools::claim_device_tools};
        use orbit_proto::{RoleSettings, tool_pins::DEVICE_TOOLS};
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        let record = async |package: &str, manager: &str, version: Option<&str>| {
            db::tools::insert(
                &db::tools::NewTool {
                    node: "mini",
                    manager,
                    package,
                    desired_version: version,
                    version_constraint: None,
                    apt_repository_id: None,
                    release: None,
                    status: if version.is_some() {
                        "installed"
                    } else {
                        "installing"
                    },
                    installed_version: version,
                    owned: version.is_some(),
                },
                Utc::now(),
            )
            .await
            .unwrap()
        };
        // Another caller's queued Node, an older engine, and nothing for the last Tool.
        let [node, engine, _] = DEVICE_TOOLS;
        let queued = record(node.package, node.manager, None).await;
        let older = record(engine.package, engine.manager, Some("0.0.1")).await;
        let on = RoleSettings {
            devices: Some(true),
            ..Default::default()
        };
        db::node_settings::set_settings("mini", &on).await.unwrap();
        let input = json!({"roles": null, "full": false});
        let op = operations::record("mini", kind::NODE_CONVERGE, input)
            .await
            .unwrap();
        operations::run(&state, op.clone(), move |_| async move {
            let sent = claim_device_tools("mini", None, false).await?;
            db::node_settings::set_settings(
                "mini",
                &RoleSettings {
                    devices: Some(false),
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?;
            let after = claim_device_tools("mini", None, false).await?;
            Ok(json!({"sent": sent.send.len(), "after": after.send.len()}))
        });
        let done = finished(&state, &op.id.to_string()).await;
        assert_eq!(done["result"], json!({"sent": 3, "after": 0}), "{done}");

        let left: Vec<_> = device_tools("mini")
            .await
            .into_iter()
            .map(|t| (t.id, t.status, t.desired_version))
            .collect();
        assert_eq!(
            left,
            [
                (queued.id, "installing".to_owned(), None),
                (older.id, "installed".to_owned(), Some("0.0.1".to_owned())),
            ]
        );
    }

    #[laravel::test(app = with_tool_agent)]
    async fn devices_changes_made_offline_apply_when_the_mac_returns(app: Application) {
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        applies_devices(&state, "mini");
        // The owner's own Homebrew Node is adopted, never sent: an unpinned order would upgrade it.
        let mut observed = state.node_states.latest("mini").unwrap();
        observed.tools.insert(
            "brew".into(),
            BTreeMap::from([("node".to_owned(), "24.0.0".to_owned())]),
        );
        observed.observed_at = Utc::now();
        state.node_states.record(observed, Utc::now());
        crate::presence::test_go_offline(&state, "mini", Utc::now()).await;
        switch(&state, "mini", json!({"devices": true})).await;
        settled_orders(&state, "mini", 0).await;

        crate::presence::test_come_online(&state, "mini", Utc::now())
            .await
            .unwrap();
        let orders = settled_orders(&state, "mini", 2).await;
        let sent: Vec<_> = orders[1].params["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["manager"].clone())
            .collect();
        assert_eq!(sent, ["npm", "npm"]);
        let node = db::tools::find("mini", "brew", "node")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.installed_version.as_deref(), Some("24.0.0"));

        // The Mac applied everything: coming back again sends nothing.
        reports_applied(&state, "mini").await;
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 2).await;
    }

    /// A node from before the pin gets it at its next converge, also when nothing else differs.
    #[laravel::test(app = with_converge_agent)]
    async fn an_in_sync_node_that_has_yet_to_pin_the_hub_key_gets_a_converge_order(
        app: Application,
    ) {
        use orbit_proto::state::KnownRoles;

        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("prod1", &[]).await;
        db::record_seal_key("prod1", &agent.seal_key("prod1"))
            .await
            .unwrap();
        let key = db::hub_key::public_key().await.unwrap();
        let mut beat = crate::presence::test_beat("prod1");
        state.presence.test_put(beat.clone(), Utc::now());
        report(&state, "prod1", &[]).await;
        let converge = async || {
            let (status, body) = post(&state, "/api/v1/nodes/prod1/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            agent.runs()
        };

        assert!(converge().await.is_empty(), "the agent cannot pin a key");

        state.node_states.record_known_roles(
            "prod1",
            KnownRoles {
                capabilities: vec![orbit_proto::HUB_KEY_PIN_CAPABILITY.into()],
                ..KnownRoles::default()
            },
        );
        let runs = converge().await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, orbit_proto::action::NODE_CONVERGE);
        assert_eq!(runs[0].params["roles"], json!([]));
        assert_eq!(runs[0].params["hub_public_key"], key);

        beat.hub_public_key = Some(key);
        state.presence.test_put(beat, Utc::now());
        assert_eq!(converge().await.len(), 1, "the node pinned the key");
    }

    /// Every Mac pins the Hub's key, also one nobody configured: at the Hub's start, and at the first report of an updated
    /// agent. An agent that cannot pin gets no order it would refuse, and one that reported the pin gets no other.
    #[laravel::test(app = with_converge_agent)]
    async fn a_mac_without_settings_gets_one_order_that_pins_the_hub_key(app: Application) {
        use orbit_proto::{action, state::KnownRoles};

        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        let key = db::hub_key::public_key().await.unwrap();
        for (name, ip) in [
            ("mini", "10.44.0.9"),
            ("studio", "10.44.0.10"),
            ("nick", "10.44.0.11"),
        ] {
            managed_mac(&state, name, ip).await;
            // Only a node with a key of its own reports. A new one has yet to say what orders are sealed to.
            db::set_nats_key(name, &format!("key-{name}"))
                .await
                .unwrap();
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
        }
        let announces = |name: &str, capability: &str| {
            let capabilities = vec![capability.into()];
            let known = KnownRoles {
                capabilities,
                ..KnownRoles::default()
            };
            state.node_states.record_known_roles(name, known);
        };
        let reports = async |name: &str, boot: uuid::Uuid, seq: u64, pinned: Option<&String>| {
            let mut facts = crate::presence::test_agent_state(agent.seal_key(name));
            facts.hub_public_key = pinned.cloned();
            let mut observed = state.node_states.latest(name).unwrap();
            observed.agent = Some(facts);
            (observed.boot_id, observed.seq) = (Some(boot), seq);
            observed.observed_at = Utc::now();
            let put = crate::presence::test_node_state_put(&state, observed, Utc::now(), true);
            assert!(put.await);
        };
        // `mini` was updated while the Hub was down. `studio` still runs the former agent, and `nick` is away.
        announces("mini", orbit_proto::HUB_KEY_PIN_CAPABILITY);
        announces("studio", orbit_proto::PRESENT_NAMES_CAPABILITY);
        announces("nick", orbit_proto::HUB_KEY_PIN_CAPABILITY);
        crate::presence::test_go_offline(&state, "nick", Utc::now()).await;

        super::reconcile_macs(&state).await.unwrap();
        let orders = settled_orders(&state, "mini", 1).await;
        assert_eq!(orders[0].kind, action::NODE_CONVERGE);
        assert_eq!(orders[0].params["hub_public_key"], key);
        assert_eq!(orders[0].params["roles"], json!([]));
        assert!(orders[0].params.get("settings").is_none(), "{orders:?}");
        for name in ["studio", "nick"] {
            super::converge_pending_mac(&state, name).await.unwrap();
            settled_orders(&state, name, 0).await;
        }

        // Once it reports the pin nothing is pending, whatever starts the check, and also after it restarted.
        let boot = uuid::Uuid::new_v4();
        reports("mini", boot, 1, Some(&key)).await;
        reports("mini", uuid::Uuid::new_v4(), 1, Some(&key)).await;
        super::reconcile_macs(&state).await.unwrap();
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 1).await;

        // The updated agent of `studio` says so in its first report, which is enough. The look that `reconcile_macs` started above
        // can be so late that it finds the same. One of the two sends the order, and the other waits for its end and looks again.
        // The agent pins the key while it carries the order out, and has reported that by then, so nothing is left to send.
        let boot = uuid::Uuid::new_v4();
        agent.hold_kind(action::NODE_CONVERGE);
        reports("studio", boot, 1, None).await;
        agent.wait_for_held_receipt().await;
        super::reconcile_mac((*state).clone(), "studio".into());
        let busy = super::converge_pending_mac(&state, "studio").await;
        assert_eq!(busy.unwrap_err().status(), StatusCode::CONFLICT);
        reports("studio", boot, 2, Some(&key)).await;
        state.bus.release_held();
        let orders = settled_orders(&state, "studio", 1).await;
        assert_eq!(orders[0].params["hub_public_key"], key);
        super::converge_pending_mac(&state, "studio").await.unwrap();
        settled_orders(&state, "studio", 1).await;
    }

    /// A Mac with settings in place gets the key alone too: an order with its settings would end its viewer.
    #[laravel::test(app = with_converge_agent)]
    async fn a_mac_with_applied_settings_pins_the_hub_key_without_them(app: Application) {
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        let settings = orbit_proto::RoleSettings {
            remote_control: Some(true),
            ..Default::default()
        };
        db::node_settings::set_settings("mini", &settings)
            .await
            .unwrap();
        reports_applied(&state, "mini").await;
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 0).await;

        state.node_states.record_known_roles(
            "mini",
            orbit_proto::state::KnownRoles {
                capabilities: vec![orbit_proto::HUB_KEY_PIN_CAPABILITY.into()],
                ..Default::default()
            },
        );
        super::converge_pending_mac(&state, "mini").await.unwrap();
        let orders = settled_orders(&state, "mini", 1).await;
        assert!(orders[0].params["hub_public_key"].is_string());
        assert!(orders[0].params.get("settings").is_none(), "{orders:?}");
    }

    const HUB_URL: &str = "https://hub.example.com:8443";

    fn with_hub_url() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({"roles": {}})));
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
            state.hub_url = Some(HUB_URL.into());
        })
    }

    /// `node` is online with the capabilities of this release's agents, and `more`. It holds the Hub's key, and `url` as the
    /// Hub's origin.
    async fn keeps_of_the_hub(state: &TestState, node: &str, more: &[&str], url: Option<&str>) {
        let agent = state.bus.agent().unwrap();
        let mut facts = crate::presence::test_agent_state(agent.seal_key(node));
        facts.hub_public_key = Some(db::hub_key::public_key().await.unwrap());
        facts.hub_url = url.map(str::to_owned);
        state.presence.test_put_agent(node, facts, Utc::now());
        let capabilities = orbit_proto::CAPABILITIES.iter().chain(more);
        state.node_states.record_known_roles(
            node,
            orbit_proto::state::KnownRoles {
                capabilities: capabilities.map(|&c| c.to_owned()).collect(),
                ..Default::default()
            },
        );
    }

    /// An installed Linux node learns the origin at its next converge, over the connection it has, once its agent takes it.
    /// This release's agents take none and get no order for it. One that reports it gets no other order.
    #[laravel::test(app = with_hub_url)]
    async fn an_installed_node_gets_the_hub_url_once_its_agent_takes_it(app: Application) {
        const ABLE: &[&str] = &[orbit_proto::HUB_URL_CAPABILITY];
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("prod1", &[]).await;
        db::record_seal_key("prod1", &agent.seal_key("prod1"))
            .await
            .unwrap();
        report(&state, "prod1", &[]).await;
        // Its firewall reports no snapshot, which is work of its own for an agent that takes one.
        let settled = orbit_proto::state::KnownRoles::default();
        let converge = async || {
            let (status, body) = post(&state, "/api/v1/nodes/prod1/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            agent.runs()
        };
        let able = |capabilities: &[&str]| {
            let known = orbit_proto::state::KnownRoles {
                capabilities: capabilities.iter().map(|&c| c.to_owned()).collect(),
                ..settled.clone()
            };
            state.node_states.record_known_roles("prod1", known);
        };

        keeps_of_the_hub(&state, "prod1", &[], None).await;
        able(&[orbit_proto::HUB_KEY_PIN_CAPABILITY]);
        assert!(converge().await.is_empty(), "its agent takes no origin");

        able(ABLE);
        let runs = converge().await;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, orbit_proto::action::NODE_CONVERGE);
        assert_eq!(runs[0].params["roles"], json!([]));
        assert_eq!(runs[0].params["hub_url"], HUB_URL);
        assert_eq!(converge().await.len(), 2, "it has yet to report it");

        keeps_of_the_hub(&state, "prod1", ABLE, Some(HUB_URL)).await;
        able(ABLE);
        assert_eq!(converge().await.len(), 2, "the node keeps the origin");

        // Another origin than the configured one, from before the Hub moved, is replaced.
        keeps_of_the_hub(&state, "prod1", ABLE, Some("https://former.example.com")).await;
        able(ABLE);
        assert_eq!(converge().await[2].params["hub_url"], HUB_URL);
    }

    /// Every order that configures an agent of this release goes without the origin, also a full one.
    #[laravel::test(app = with_hub_url)]
    async fn a_node_that_takes_no_hub_url_is_configured_without_it(app: Application) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("prod1", &[("database", "active")]).await;
        db::record_seal_key("prod1", &agent.seal_key("prod1"))
            .await
            .unwrap();
        report(&state, "prod1", &[("database", true)]).await;
        keeps_of_the_hub(&state, "prod1", &[], None).await;
        let body = json!({"full": true});
        let (status, body) = post(&state, "/api/v1/nodes/prod1/converge", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        finished(&state, body["data"]["id"].as_str().unwrap()).await;
        let runs = agent.runs();
        let order = runs
            .iter()
            .find(|run| run.kind == orbit_proto::action::NODE_CONVERGE)
            .unwrap();
        assert!(order.params["hub_public_key"].is_string());
        assert!(order.params.get("hub_url").is_none());
    }

    /// `reconcile_mac` brings a Mac the origin in one order. A Mac whose agent takes none is asked for nothing, and one that
    /// reports the origin starts no other converge.
    #[laravel::test(app = with_hub_url)]
    async fn a_mac_gets_the_hub_url_in_one_order_once_its_agent_takes_it(app: Application) {
        const ABLE: &[&str] = &[orbit_proto::HUB_URL_CAPABILITY];
        let state = state(&app).await;
        for (name, ip) in [("mini", "10.44.0.9"), ("studio", "10.44.0.10")] {
            managed_mac(&state, name, ip).await;
        }
        keeps_of_the_hub(&state, "mini", ABLE, None).await;
        keeps_of_the_hub(&state, "studio", &[], None).await;

        super::reconcile_macs(&state).await.unwrap();
        let orders = settled_orders(&state, "mini", 1).await;
        assert_eq!(orders[0].kind, orbit_proto::action::NODE_CONVERGE);
        assert_eq!(orders[0].params["hub_url"], HUB_URL);
        assert_eq!(orders[0].params["roles"], json!([]));
        assert!(orders[0].params.get("settings").is_none(), "{orders:?}");
        super::converge_pending_mac(&state, "studio").await.unwrap();
        settled_orders(&state, "studio", 0).await;

        keeps_of_the_hub(&state, "mini", ABLE, Some(HUB_URL)).await;
        super::reconcile_macs(&state).await.unwrap();
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 1).await;
        settled_orders(&state, "studio", 0).await;
    }

    /// Without a configured origin nobody is asked to keep one, and nothing else is told in its place.
    #[laravel::test(app = with_converge_agent)]
    async fn a_hub_without_an_origin_sends_none(app: Application) {
        const ABLE: &[&str] = &[orbit_proto::HUB_URL_CAPABILITY];
        let state = state(&app).await;
        managed_mac(&state, "mini", "10.44.0.9").await;
        keeps_of_the_hub(&state, "mini", ABLE, None).await;
        super::converge_pending_mac(&state, "mini").await.unwrap();
        settled_orders(&state, "mini", 0).await;
    }

    #[laravel::test(app = with_converge_agent)]
    async fn fleet_root_ca_drift_dispatches_a_converge_order_without_roles(app: Application) {
        use orbit_proto::{action, pki::sha256_hex};

        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("prod1", &[]).await;
        db::record_seal_key("prod1", &agent.seal_key("prod1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("prod1", Utc::now())
            .await
            .unwrap();
        let pem = crate::pki::generate(false).await.unwrap().certificate;
        let expected = sha256_hex(pem.as_bytes());
        report(&state, "prod1", &[]).await;

        let doctor_path = "/api/v1/nodes/prod1/doctor";
        let (_, before) = call(&state, Method::GET, doctor_path, None).await;
        assert_eq!(before["data"]["health"], "healthy", "{before}");
        let mut observed = state.node_states.latest("prod1").unwrap();
        observed.fleet_root_ca_sha256 = Some("missing".into());
        state.node_states.record(observed, Utc::now());

        let (status, doctor) = call(&state, Method::GET, doctor_path, None).await;
        assert_eq!(status, StatusCode::OK, "{doctor}");
        assert_eq!(doctor["data"]["health"], "drifted", "{doctor}");
        let items = doctor["data"]["drift"]["items"].as_array().unwrap();
        assert!(
            items.contains(&json!({
                "family": "host", "resource": "fleet_root_ca",
                "expected": expected, "observed": "missing", "matches": false, "unverifiable": false
            })),
            "{items:?}"
        );

        let (status, body) = post(&state, "/api/v1/nodes/prod1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].kind, action::NODE_CONVERGE);
        assert_eq!(runs[0].params["roles"], json!([]));
        assert_eq!(runs[0].params["fleet_root_ca"], pem);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_that_differs_gets_work_and_full_ignores_the_state(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        report(&state, "n1", &[("websocket", false)]).await;
        let (_, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert!(
            done["error"]
                .as_str()
                .is_some_and(|e| e.contains("has no seal key yet")),
            "drifted node must attempt to dispatch an order: {done}"
        );

        report(&state, "n1", &[("websocket", true)]).await;
        let (_, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"full": true})),
        )
        .await;
        assert_eq!(
            body["data"]["input"],
            json!({"roles": null, "full": true, "operator": true})
        );
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert!(
            done["error"]
                .as_str()
                .is_some_and(|e| e.contains("has no seal key yet")),
            "full converge must ignore in-sync state and attempt to dispatch an order: {done}"
        );
        // A failed converge keeps an active role active.
        let roles = db::list_roles("n1").await.unwrap();
        assert_eq!(roles[0].status, "active");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_node_without_a_fresh_state_gets_work(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        let (_, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error"], "n1: node is offline");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn admission_refuses_bad_scope_body_and_busy_nodes(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        node("n2", &[("database", "pending")]).await;

        let (status, body) = post(&state, "/api/v1/nodes/nope/converge", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"roles": ["database"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"roles": ["nope"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/converge",
            Some(json!({"base": true})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        // A role change in progress holds the node.
        let (status, body) = post(&state, "/api/v1/nodes/n2/converge", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "node.busy");

        // While a converge holds n1, neither another converge nor a role change starts.
        let claim = state
            .locks
            .try_claim([orbit_hub_core::testing::node_lock("n1").await])
            .unwrap();
        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "operation.target_busy");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/n1/roles",
            Some(json!({"role": "database"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "operation.target_busy");
        let (status, body) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "operation.target_busy");
        drop(claim);
        let roles = db::list_roles("n1").await.unwrap();
        assert_eq!(roles.len(), 1, "the refused role add recorded nothing");

        // Durable running node.add or node.remove in SQLite (even with empty node_locks) also
        // refuses converge with 409 operation.target_busy.
        for (op_kind, op_input) in [
            (
                crate::operations::kind::NODE_ADD,
                json!({"name": "n1", "roles": []}),
            ),
            (
                crate::operations::kind::NODE_REMOVE,
                json!({"offline": false, "force": true}),
            ),
        ] {
            let mut running = crate::operations::record("n1", op_kind, op_input)
                .await
                .unwrap();
            let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{op_kind}: {body}");
            assert_eq!(body["error"]["code"], "operation.target_busy");
            let (status, body) = post(
                &state,
                "/api/v1/nodes/converge",
                Some(json!({"nodes": ["n1"]})),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "many {op_kind}: {body}");
            assert_eq!(body["error"]["code"], "operation.target_busy");
            running.status = db::Status::Succeeded;
            running.finished_at = Some(Utc::now());
            db::finish_operation(&running).await.unwrap();
        }

        // So does an open Hub release, from its admission on: it would restart the Hub under the converge.
        let (mut release, _) = crate::hub_release::records::admit(
            "n1",
            crate::hub_release::records::Admission {
                commit: &"b".repeat(40),
                previous: &"a".repeat(40),
                trigger: crate::hub_release::records::Trigger::Auto,
                restore_from: None,
            },
        )
        .await
        .unwrap();
        for (path, input) in [
            ("/api/v1/nodes/n1/converge", None),
            ("/api/v1/nodes/converge", Some(json!({"nodes": ["n1"]}))),
        ] {
            let (status, body) = post(&state, path, input).await;
            assert_eq!(status, StatusCode::CONFLICT, "{path}: {body}");
            assert_eq!(body["error"]["code"], "operation.target_busy");
        }
        assert!(
            crate::hub_release::automation::open_converge()
                .await
                .unwrap()
                .is_none(),
            "a refused converge records nothing"
        );
        let released = crate::hub_release::ResultRecord {
            outcome: crate::hub_release::Outcome::Verified,
            error_code: None,
            message: None,
            snapshot: None,
        };
        crate::hub_release::finish_hub_release(&mut release, Ok(json!(released)))
            .await
            .unwrap();
    }

    /// A converge that waits behind a deploy already owns its node: only a waiting template refresh does not.
    #[laravel::test(app = crate::app::testing)]
    async fn a_converge_queued_behind_a_deploy_refuses_a_duplicate(app: Application) {
        let state = state(&app).await;
        for (name, uri, body) in [
            ("n1", "/api/v1/nodes/n1/converge", None),
            (
                "n2",
                "/api/v1/nodes/converge",
                Some(json!({"nodes": ["n2"]})),
            ),
        ] {
            node(name, &[("app-dev", "active")]).await;
            let deploy = crate::operations::record(
                name,
                crate::operations::kinds::instances::DEPLOY,
                json!({"instance_id": 1}),
            )
            .await
            .unwrap();
            assert_eq!(deploy.status, db::Status::Running);
            let (status, queued) = post(&state, uri, body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
            assert_eq!(queued["data"]["status"], "queued", "{queued}");
            for (uri, body) in [
                (format!("/api/v1/nodes/{name}/converge"), None),
                (
                    "/api/v1/nodes/converge".to_owned(),
                    Some(json!({"nodes": [name]})),
                ),
            ] {
                let (status, refused) = post(&state, &uri, body).await;
                assert_eq!(status, StatusCode::CONFLICT, "{uri}: {refused}");
                assert_eq!(refused["error"]["code"], "operation.target_busy");
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_reads_show_health_and_the_drift_record_from_each_report(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active"), ("database", "active")]).await;
        crate::presence::test_seen("n1", "0.1.0", Utc::now())
            .await
            .unwrap();
        let listed = |state: &TestState| {
            let state = state.clone();
            async move {
                let (_, list) = call(&state, Method::GET, "/api/v1/nodes", None).await;
                list["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|node| node["name"] == "n1")
                    .unwrap()
                    .clone()
            }
        };
        // No report yet: nothing can be checked.
        assert_eq!(listed(&state).await["health"], "unverified");
        let (_, show) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
        assert_eq!(show["data"]["drift"]["reported_at"], Value::Null);
        assert_eq!(show["data"]["drift"]["items"][0]["unverifiable"], true);

        // A report where database drifted; the record follows it without any converge.
        report(&state, "n1", &[("websocket", true), ("database", false)]).await;
        let entry = listed(&state).await;
        assert_eq!(entry["health"], "drifted");
        let (_, show) = call(&state, Method::GET, "/api/v1/nodes/n1", None).await;
        assert_eq!(entry["drift"], show["data"]["drift"]);
        assert_eq!(
            show["data"]["drift"]["items"],
            json!([
                {"family": "role", "resource": "database", "expected": "in_sync",
                 "observed": "changed", "matches": false, "unverifiable": false},
                {"family": "role", "resource": "websocket", "expected": "in_sync",
                 "observed": "in_sync", "matches": true, "unverifiable": false},
                {"family": "firewall", "resource": "host", "expected": "enforce",
                 "observed": "enforce", "matches": true, "unverifiable": false},
            ])
        );
        report(&state, "n1", &[("websocket", true), ("database", true)]).await;
        assert_eq!(listed(&state).await["health"], "healthy");
    }

    #[laravel::test(app = with_converge_agent)]
    async fn converge_dispatches_all_independent_nodes_before_any_receipt(app: Application) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        for name in ["n1", "n2"] {
            node(name, &[("database", "active")]).await;
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            crate::presence::test_heartbeat(name, Utc::now())
                .await
                .unwrap();
        }
        agent.hold(true);
        let (status, reply) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1", "n2"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        while agent.pending_count() < 2 {
            agent.wait_for_held_receipt().await;
        }
        let mut nodes: Vec<_> = agent.runs().into_iter().map(|run| run.node).collect();
        nodes.sort();
        assert_eq!(nodes, ["n1", "n2"]);
        state.bus.release_held();
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }

    /// A fleet converge sends each node only its drifted roles, and the broker host's `nats` converge goes after the
    /// other node finished. Once both report in sync, a second pass sends no role order: no role mutation and no
    /// broker reload.
    #[laravel::test(app = with_converge_agent)]
    async fn broker_work_goes_last_and_a_second_pass_sends_no_role_order(app: Application) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        node("broker", &[("nats", "active"), ("vpn", "active")]).await;
        node("db", &[("database", "active"), ("app-prod", "active")]).await;
        for name in ["broker", "db"] {
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            crate::presence::test_heartbeat(name, Utc::now())
                .await
                .unwrap();
        }
        report(&state, "broker", &[("nats", false), ("vpn", true)]).await;
        report(&state, "db", &[("database", false), ("app-prod", true)]).await;
        let role_orders = || {
            agent
                .runs()
                .into_iter()
                .filter(|run| run.kind == orbit_proto::action::NODE_CONVERGE)
                .map(|run| (run.node, run.params["roles"].clone()))
                .collect::<Vec<_>>()
        };

        let (status, reply) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["broker", "db"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(reply["data"]["input"]["full"], false);
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            role_orders(),
            [
                ("db".to_owned(), json!(["database"])),
                ("broker".to_owned(), json!(["nats"])),
            ]
        );

        report(&state, "broker", &[("nats", true), ("vpn", true)]).await;
        report(&state, "db", &[("database", true), ("app-prod", true)]).await;
        let (_, reply) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["broker", "db"]})),
        )
        .await;
        let done = finished(&state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        for name in ["broker", "db"] {
            assert_eq!(
                done["result"]["nodes"][name]["status"], "unchanged",
                "{done}"
            );
        }
        assert_eq!(
            role_orders().len(),
            2,
            "the second pass sends no role order"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn converging_many_nodes_skips_matching_nodes_and_reports_each(app: Application) {
        let state = state(&app).await;
        node("n1", &[("websocket", "active")]).await;
        node("n2", &[("app-dev", "active"), ("database", "active")]).await;
        node("n3", &[("database", "active")]).await;
        report(&state, "n1", &[("websocket", true)]).await;
        report(&state, "n2", &[("app-dev", true), ("database", true)]).await;

        let (status, body) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1", "n2"]})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["node"], "*");
        assert_eq!(body["data"]["kind"], "node.converge");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["n1"]["status"], "unchanged");
        assert_eq!(done["result"]["nodes"]["n2"]["status"], "unchanged");

        // Every node by default; n3 reports no state, so it needs work, and it is offline.
        let (_, body) = post(&state, "/api/v1/nodes/converge", None).await;
        assert_eq!(body["data"]["input"]["nodes"], json!(["n1", "n2", "n3"]));
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert_eq!(done["error"], "n3: node is offline");

        let (status, _) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["nope"]})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, reply) = post(
            &state,
            "/api/v1/nodes/converge",
            Some(json!({"nodes": ["n1", "n1"]})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply["error"]["code"], "validation.failed");
    }

    /// Round-4 Finding 1b: node and fleet converge refuse to activate or converge a singleton role
    /// (`vpn`, `dns`, `hub`, `websocket`, `mail-dev`, `nats`, `bus`) while another node holds it (`db::other_role_holder`), with
    /// Orbit's `node.role_conflict` code — both at admission and during execution/resume.
    #[laravel::test(app = crate::app::testing)]
    async fn converge_refuses_singleton_role_held_by_another_node(app: Application) {
        let state = state(&app).await;
        // SQLite keeps one `nats` and one `bus` row at most (`node_roles_single_nats`, `node_roles_single_bus`), so two
        // nodes cannot hold either at all.
        for role in ["nats", "bus"] {
            second_row_is_refused(role).await;
        }
        for singleton in orbit_proto::SINGLETON_ROLES
            .iter()
            .copied()
            .filter(|role| !["nats", "bus"].contains(role))
        {
            let public = orbit_proto::ownership_name(singleton);
            let first = format!("{singleton}-1");
            let second = format!("{singleton}-2");
            // `first` failed without checking in; `second` holds the active singleton.
            node(&first, &[(singleton, "failed"), ("app-dev", "active")]).await;
            node(&second, &[(singleton, "active")]).await;
            if singleton == "mail-dev" {
                crate::api::resource_tests::mailpit::seed_fleet_route(&state, &second).await;
            }
            report(&state, &first, &[(singleton, true), ("app-dev", true)]).await;
            report(&state, &second, &[(singleton, true)]).await;

            // Single-node converge on `first` refuses with 422 node.role_conflict.
            let (status, body) =
                post(&state, &format!("/api/v1/nodes/{first}/converge"), None).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{singleton}: {body}"
            );
            assert_eq!(body["error"]["code"], "node.role_conflict");
            assert_eq!(
                body["error"]["message"],
                format!("Role [{public}] is already assigned to node [{second}].")
            );
            assert_eq!(
                db::get_role(&first, singleton)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );

            // Fleet converge including `first` also refuses with 422 node.role_conflict.
            let (status, body) = post(
                &state,
                "/api/v1/nodes/converge",
                Some(json!({"nodes": [&first, &second]})),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{singleton}: {body}"
            );
            assert_eq!(body["error"]["code"], "node.role_conflict");
            assert_eq!(
                db::get_role(&first, singleton)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );

            // Converging `second` (the active holder) still succeeds while `first` never checked in.
            let (status, body) =
                post(&state, &format!("/api/v1/nodes/{second}/converge"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{singleton}: {body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{singleton}: {done}");

            // Scoping `first` away from the conflicting singleton role still succeeds.
            let (status, body) = post(
                &state,
                &format!("/api/v1/nodes/{first}/converge"),
                Some(json!({"roles": ["app-dev"]})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{singleton}: {body}");
            let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{singleton}: {done}");
            assert_eq!(
                db::get_role(&first, singleton)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );

            // Even if a converge job already started or resumed (bypassing admission) and `first`
            // reports the singleton in sync, execution refuses with `node.role_conflict` and never
            // promotes `first`'s failed role to active.
            let target = crate::operations::converge::Target::of(
                &db::get_node(&first).await.unwrap().unwrap(),
                None,
            );
            let claim = state
                .locks
                .try_claim([orbit_hub_core::testing::node_lock(&first).await])
                .unwrap();
            let err = crate::operations::converge::run((*state).clone(), vec![target], false)
                .await
                .unwrap_err();
            drop(claim);
            assert!(
                err.message().contains("node.role_conflict")
                    && err.message().contains(&format!(
                        "Role [{public}] is already assigned to node [{second}]."
                    )),
                "{singleton}: {err}"
            );
            assert_eq!(
                db::get_role(&first, singleton)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );
            // The Hub's role is one singleton under two names: free it for the other name's round.
            for name in [&first, &second] {
                db::delete_role(name, singleton).await.unwrap();
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn fleet_converge_refuses_duplicate_singleton_within_one_batch(app: Application) {
        let state = state(&app).await;
        // Neither node checked in, so neither blocks the other via `other_role_holder`, yet
        // converging both in one batch must refuse with `node.role_conflict`.
        for role in ["nats", "bus"] {
            second_row_is_refused(role).await;
        }
        node("bystander", &[("app-dev", "active")]).await;
        // The Hub's role is one singleton under both of its names.
        let (hub, former) = (orbit_proto::HUB_ROLE, orbit_proto::LEGACY_HUB_ROLE);
        for (held, singleton) in [("vpn", "vpn"), (former, hub), (hub, former)] {
            let (a, b) = (format!("{held}-a"), format!("{held}-b"));
            node(&a, &[(held, "failed")]).await;
            node(&b, &[(singleton, "failed")]).await;
            let (status, body) = post(
                &state,
                "/api/v1/nodes/converge",
                Some(json!({"nodes": ["bystander", &a, &b]})),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"]["code"], "node.role_conflict");
            let public = orbit_proto::ownership_name(singleton);
            let refusal = format!("Role [{public}] is already assigned to node [{a}].");
            assert_eq!(body["error"]["message"], refusal);

            // A job already past admission plans no work for the second holder either.
            let mut targets = Vec::new();
            for name in [&a, &b] {
                let node = db::get_node(name).await.unwrap().unwrap();
                targets.push(crate::operations::converge::Target::of(&node, None));
            }
            assert_eq!(
                targets[1].roles[0].0, singleton,
                "orders keep the held name"
            );
            let claim = state
                .locks
                .try_claim([
                    orbit_hub_core::testing::node_lock(&a).await,
                    orbit_hub_core::testing::node_lock(&b).await,
                ])
                .unwrap();
            let error = crate::operations::converge::run((*state).clone(), targets, false)
                .await
                .unwrap_err();
            drop(claim);
            assert!(error.message().contains(&refusal), "{error}");
        }
    }

    #[laravel::test(app = with_converge_agent)]
    async fn converge_skips_quiet_online_node_past_75s_and_does_not_skip_offline_node(
        app: Application,
    ) {
        let state = state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        node("n1", &[("websocket", "active")]).await;
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_heartbeat("n1", now).await.unwrap();
        report(&state, "n1", &[("websocket", true)]).await;

        // Age the recorded state past 75 s while keeping n1 online: converge still skips all work.
        let old_at = now - chrono::TimeDelta::minutes(10);
        let mut old_state = state.node_states.latest("n1").unwrap();
        old_state.observed_at = old_at;
        state.node_states.record(old_state, old_at);

        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["nodes"]["n1"]["status"], "unchanged",
            "{done}"
        );
        assert!(agent.runs().is_empty(), "quiet online node needs no order");

        // Take n1 offline: converge must not treat its cached state as unchanged.
        crate::presence::test_heartbeat("n1", old_at).await.unwrap();
        let (status, body) = post(&state, "/api/v1/nodes/n1/converge", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .is_some_and(|e| e.contains("node is offline")),
            "{done}"
        );
    }

    /// A Hub whose nodes apply each Terminal order and report it back. `bare` lacks Rex, `broken` cannot run it, `dead`
    /// refuses the order, and `stuck` cannot end a peer's connections.
    fn with_terminal_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new_with_node(|node, kind, params| {
                use orbit_proto::{ActionError, action};
                match kind {
                    action::REMOTE_CONTROL_TERMINAL_CONVERGE if node != "dead" => {
                        let order: TerminalOrder = serde_json::from_value(params.clone()).unwrap();
                        assert_eq!(order.validate(), Ok(()));
                        let status = match node {
                            _ if !order.enabled => "off",
                            "bare" => "not_installed",
                            "broken" => "failed",
                            _ => "ready",
                        };
                        let mut state = terminal_report(node, status, Some(&order.digest()));
                        // The Mac's screen is set up as it wants it, as every report of it says.
                        state["role_settings"] = json!(screen_on().digest());
                        Ok(json!({"state": state}))
                    }
                    action::REMOTE_CONTROL_DROP_PEER if node != "stuck" => {
                        Ok(json!({"dropped": 0}))
                    }
                    action::REMOTE_CONTROL_TERMINAL_CONVERGE | action::REMOTE_CONTROL_DROP_PEER => {
                        Err(ActionError::coded("terminal.failed", "the node refused it"))
                    }
                    _ => Ok(json!({"roles": {}})),
                }
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    fn screen_on() -> orbit_proto::RoleSettings {
        orbit_proto::RoleSettings {
            remote_control: Some(true),
            ..Default::default()
        }
    }

    type TerminalOrder = orbit_proto::remote_control::RemoteControlTerminalOrder;

    fn terminal_report(node: &str, status: &str, digest: Option<&str>) -> Value {
        json!({
            "node": node, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
            "reboot_required": false, "remote_control_terminal": status,
            "remote_control_terminal_digest": digest,
        })
    }

    /// `name`'s last report reaches the Hub, and what it starts ends.
    async fn terminal_reports(state: &TestState, name: &str, status: &str, digest: Option<&str>) {
        let report = serde_json::from_value(terminal_report(name, status, digest)).unwrap();
        crate::presence::test_report(state, report, Utc::now())
            .await
            .unwrap();
        terminal_settled(state).await;
    }

    /// Waits until no Terminal check is under way or waits: from its trigger to its receipt each holds one of the two.
    async fn terminal_settled(state: &TestState) {
        let busy = |name: &str| {
            [ResourceKind::TerminalCheck, ResourceKind::TerminalSend]
                .into_iter()
                .any(|kind| state.locks.held(&Key::new(kind, name)))
        };
        let nodes = db::list_nodes(None, 100).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while nodes.iter().any(|node| busy(&node.name)) {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the Terminal checks end");
    }

    /// An enrolled, online node whose agent can run Terminal, with `nick` as its login user.
    async fn terminal_node(state: &TestState, name: &str, ip: &str, platform: &str) {
        let agent = state.bus.agent().unwrap();
        node(name, &[]).await;
        db::node_settings::set_platform(name, platform)
            .await
            .unwrap();
        db::access::set_address(name, Some(ip)).await.unwrap();
        db::node_settings::set_login_user(name, Some("nick"))
            .await
            .unwrap();
        db::set_nats_key(name, &format!("U{}", name.to_uppercase()))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, Utc::now())
            .await
            .unwrap();
        terminal_capable(state, name);
    }

    fn terminal_capable(state: &TestState, name: &str) {
        let capability = orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY;
        let known = orbit_proto::state::KnownRoles {
            capabilities: vec![capability.into()],
            ..Default::default()
        };
        state.node_states.record_known_roles(name, known);
    }

    async fn operator(name: &str, ip: &str) {
        db::access::insert_operator_node(name, ip, "ios", Utc::now())
            .await
            .unwrap();
    }

    /// The Terminal orders of the nodes from the `seen`th run on, by node, once every check ended.
    async fn terminal_orders(state: &TestState, seen: &mut usize) -> Vec<(String, Value)> {
        terminal_settled(state).await;
        let runs = state.bus.agent().unwrap().runs();
        let mut orders: Vec<_> = runs[*seen..]
            .iter()
            .filter(|run| run.kind == orbit_proto::action::REMOTE_CONTROL_TERMINAL_CONVERGE)
            .map(|run| (run.node.clone(), run.params.clone()))
            .collect();
        *seen = runs.len();
        orders.sort_by(|a, b| a.0.cmp(&b.0));
        orders
    }

    /// The order that serves `node` at `10.44.0.<ip>` as `user` to `10.44.0.<peer>` each.
    fn terminal_on(node: &str, user: &str, ip: u8, peers: &[u8]) -> (String, Value) {
        let address = |last: &u8| format!("10.44.0.{last}");
        let peers: Vec<_> = peers.iter().map(address).collect();
        let order = json!({
            "enabled": true, "login_user": user, "listen_ip": address(&ip), "allowed_peers": peers,
        });
        (node.to_owned(), order)
    }

    fn terminal_off(node: &str) -> (String, Value) {
        let order = json!({"enabled": false, "allowed_peers": []});
        (node.to_owned(), order)
    }

    /// One request of a caller with Hub authority, which has to succeed.
    async fn ask(state: &TestState, method: Method, path: &str, body: Option<Value>) {
        let uri = format!("/api/v1/nodes/{path}");
        let (status, reply) = call(state, method, &uri, body).await;
        assert!(status.is_success(), "{path}: {status} {reply}");
    }

    async fn switch_terminal(state: &TestState, node: &str, on: bool) {
        let settings = json!({"settings": {"remote_control_terminal": on}});
        ask(state, Method::PATCH, node, Some(settings)).await;
    }

    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_each_trigger_sends_one_order_with_exactly_the_direct_grants(
        app: Application,
    ) {
        use crate::api::tests::SERVING_NODE;
        let state = state(&app).await;
        crate::api::tests::record_serving().await;
        terminal_node(&state, "beast", "10.44.0.20", "linux").await;
        terminal_node(&state, "shark", "10.44.0.21", "linux").await;
        operator("phone", "10.44.0.30").await;
        operator("admin", "10.44.0.41").await;
        db::access::add_grant("admin", SERVING_NODE, Utc::now())
            .await
            .unwrap();
        let mut seen = 0;

        // A node that holds no order yet gets the one that serves nobody, from its report.
        terminal_reports(&state, "beast", "off", None).await;
        assert_eq!(
            terminal_orders(&state, &mut seen).await,
            [terminal_off("beast")]
        );
        // Its account and its grants are no part of it.
        ask(
            &state,
            Method::PATCH,
            "beast",
            Some(json!({"login_user": "eve"})),
        )
        .await;
        ask(&state, Method::PUT, "beast/access/phone", None).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, []);

        // The switch. Hub authority is no grant.
        switch_terminal(&state, "beast", true).await;
        let expected = [terminal_on("beast", "eve", 20, &[30])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
        switch_terminal(&state, "shark", true).await;
        let expected = [terminal_on("shark", "nick", 21, &[])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // The login user.
        ask(
            &state,
            Method::PATCH,
            "beast",
            Some(json!({"login_user": "nick"})),
        )
        .await;
        let expected = [terminal_on("beast", "nick", 20, &[30])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // A grant, one that exists already, and one to itself.
        ask(&state, Method::PUT, "shark/access/phone", None).await;
        ask(&state, Method::PUT, "shark/access/phone", None).await;
        let expected = [terminal_on("shark", "nick", 21, &[30])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
        ask(&state, Method::PUT, "beast/access/beast", None).await;
        let expected = [terminal_on("beast", "nick", 20, &[20, 30])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // A consumer's new address reaches every node that allowed it.
        let readdress = Some(json!({"wireguard_ip": "10.44.0.5"}));
        ask(&state, Method::PATCH, "phone", readdress).await;
        let expected = [
            terminal_on("beast", "nick", 20, &[5, 20]),
            terminal_on("shark", "nick", 21, &[5]),
        ];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // A removed grant.
        ask(&state, Method::DELETE, "beast/access/beast", None).await;
        let expected = [terminal_on("beast", "nick", 20, &[5])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // A node that lost its order asks for it with a report without a digest. The digest it then reports is the order's.
        let applied = |order: &(String, Value)| {
            serde_json::from_value::<TerminalOrder>(order.1.clone())
                .unwrap()
                .digest()
        };
        terminal_reports(&state, "beast", "starting", None).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
        let held = state.node_states.latest("beast").unwrap();
        let digest = applied(&expected[0]);
        assert_eq!(held.remote_control_terminal_digest.as_ref(), Some(&digest));
        terminal_reports(&state, "beast", "ready", Some(&digest)).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, []);

        // Startup checks every node: here a grant made while the Hub was down.
        db::access::add_grant("admin", "shark", Utc::now())
            .await
            .unwrap();
        state.reconcile_terminals(None);
        let expected = [terminal_on("shark", "nick", 21, &[5, 41])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        // A removed node goes from every allowlist.
        let offline = Some(json!({"offline": true, "force": true}));
        ask(&state, Method::DELETE, "phone", offline).await;
        let expected = [
            terminal_on("beast", "nick", 20, &[]),
            terminal_on("shark", "nick", 21, &[41]),
        ];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        switch_terminal(&state, "shark", false).await;
        assert_eq!(
            terminal_orders(&state, &mut seen).await,
            [terminal_off("shark")]
        );
    }

    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_orders_wait_for_an_online_agent_that_can_apply_them(app: Application) {
        let state = state(&app).await;
        terminal_node(&state, "beast", "10.44.0.20", "linux").await;
        let mut seen = 0;
        let unable = orbit_proto::state::KnownRoles::default();
        state.node_states.record_known_roles("beast", unable);
        switch_terminal(&state, "beast", true).await;
        terminal_reports(&state, "beast", "off", None).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, []);

        terminal_capable(&state, "beast");
        crate::presence::test_go_offline(&state, "beast", Utc::now()).await;
        ask(&state, Method::PUT, "beast/access/beast", None).await;
        terminal_reports(&state, "beast", "off", None).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, []);

        // Its return alone is enough: the last report may have come before the connection was seen.
        let conn = crate::presence::ConnId {
            server_id: "nats".into(),
            cid: 7,
        };
        assert!(crate::presence::test_connect(&state, "beast", conn, Utc::now()).await);
        let expected = [terminal_on("beast", "nick", 20, &[20])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
    }

    /// Changes that come while an order is under way make one more order, with all of them.
    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_changes_during_a_send_share_the_next_order(app: Application) {
        let state = state(&app).await;
        terminal_node(&state, "beast", "10.44.0.20", "linux").await;
        switch_terminal(&state, "beast", true).await;
        let mut seen = 0;
        terminal_orders(&state, &mut seen).await;
        let key = Key::new(ResourceKind::TerminalSend, "beast");
        let under_way = state.locks.claim([key], None).await.unwrap();
        for (name, ip) in [
            ("a", "10.44.0.31"),
            ("b", "10.44.0.32"),
            ("c", "10.44.0.33"),
        ] {
            operator(name, ip).await;
            ask(&state, Method::PUT, &format!("beast/access/{name}"), None).await;
        }
        ask(&state, Method::DELETE, "beast/access/b", None).await;
        drop(under_way);
        let expected = [terminal_on("beast", "nick", 20, &[31, 33])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
    }

    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_that_does_not_run_is_sent_again_by_a_converge_and_never_by_a_report(
        app: Application,
    ) {
        let state = state(&app).await;
        let mut seen = 0;
        for (name, ip, last, platform, status) in [
            ("bare", "10.44.0.20", 20, "linux", "not_installed"),
            ("broken", "10.44.0.21", 21, "linux", "failed"),
            ("mini", "10.44.0.22", 22, "macos", "ready"),
        ] {
            terminal_node(&state, name, ip, platform).await;
            switch_terminal(&state, name, true).await;
            let expected = [terminal_on(name, "nick", last, &[])];
            assert_eq!(terminal_orders(&state, &mut seen).await, expected);
            let digest = state
                .node_states
                .latest(name)
                .unwrap()
                .remote_control_terminal_digest
                .unwrap();
            for _ in 0..3 {
                terminal_reports(&state, name, status, Some(&digest)).await;
            }
            state.reconcile_terminals(None);
            assert_eq!(terminal_orders(&state, &mut seen).await, [], "{name}");

            let converge = async || {
                let uri = format!("/api/v1/nodes/{name}/converge");
                let (code, body) = post(&state, &uri, None).await;
                assert_eq!(code, StatusCode::ACCEPTED, "{body}");
                let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
                done["result"]["nodes"][name].clone()
            };
            let outcome = converge().await;
            assert_eq!(outcome["remote_control_terminal"], status, "{outcome}");
            assert_eq!(terminal_orders(&state, &mut seen).await, expected);

            // Off, there is nothing to try again.
            switch_terminal(&state, name, false).await;
            assert_eq!(
                terminal_orders(&state, &mut seen).await,
                [terminal_off(name)]
            );
            let outcome = converge().await;
            assert_eq!(outcome.get("remote_control_terminal"), None, "{outcome}");
            assert_eq!(terminal_orders(&state, &mut seen).await, []);
        }
    }

    /// A node that refuses its order is asked again by its next report, not at once.
    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_refused_order_waits_for_the_next_report(app: Application) {
        let state = state(&app).await;
        terminal_node(&state, "dead", "10.44.0.20", "linux").await;
        let mut seen = 0;
        switch_terminal(&state, "dead", true).await;
        let expected = [terminal_on("dead", "nick", 20, &[])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
        terminal_reports(&state, "dead", "off", None).await;
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);
    }

    /// The grant is gone although the peer's connections could not be ended, so the allowlist follows it.
    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_a_failed_revocation_still_takes_the_peer_off_the_allowlist(app: Application) {
        let state = state(&app).await;
        terminal_node(&state, "stuck", "10.44.0.20", "linux").await;
        operator("phone", "10.44.0.30").await;
        operator("tablet", "10.44.0.31").await;
        for consumer in ["phone", "tablet"] {
            db::access::add_grant(consumer, "stuck", Utc::now())
                .await
                .unwrap();
        }
        let mut seen = 0;
        switch_terminal(&state, "stuck", true).await;
        let expected = [terminal_on("stuck", "nick", 20, &[30, 31])];
        assert_eq!(terminal_orders(&state, &mut seen).await, expected);

        let offline = json!({"offline": true, "force": true});
        for (uri, body, left) in [
            ("/api/v1/nodes/stuck/access/phone", None, &[31][..]),
            ("/api/v1/nodes/tablet", Some(offline), &[]),
        ] {
            let (status, reply) = call(&state, Method::DELETE, uri, body).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
            assert_eq!(reply["error"]["code"], "node_access.revoke_failed");
            let expected = [terminal_on("stuck", "nick", 20, left)];
            assert_eq!(terminal_orders(&state, &mut seen).await, expected);
        }
    }

    /// A Mac's screen is not set up again for its Terminal, so a viewer stays connected.
    #[laravel::test(app = with_terminal_agent)]
    async fn terminal_switch_sends_a_mac_no_screen_order(app: Application) {
        let state = state(&app).await;
        terminal_node(&state, "mini", "10.44.0.9", "macos").await;
        let screen = screen_on();
        db::node_settings::set_settings("mini", &screen)
            .await
            .unwrap();
        report(&state, "mini", &[]).await;
        let mut observed = state.node_states.latest("mini").unwrap();
        observed.role_settings = Some(screen.digest());
        state.node_states.record(observed, Utc::now());
        for on in [true, false] {
            switch_terminal(&state, "mini", on).await;
            terminal_settled(&state).await;
            let mac = db::get_node("mini").await.unwrap().unwrap();
            assert_eq!(mac.settings.digest(), screen.digest());
            // As when the Mac returns.
            super::converge_pending_mac(&state, "mini").await.unwrap();
        }
        let kinds: Vec<_> = state
            .bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .map(|run| run.kind)
            .collect();
        assert_eq!(
            kinds,
            [orbit_proto::action::REMOTE_CONTROL_TERMINAL_CONVERGE; 2]
        );
    }
}
