//! Enrollment and role jobs.
use super::{
    JobError, JobResult, cancel, current_operation, db_err, load_node, load_step, online,
    record_step, require_online, send_action, send_step,
};
use crate::{AppState, bootstrap::Target, db};
use chrono::{DateTime, Utc};
use orbit_hub_core::development_mail;
use orbit_proto::node_key::NodeKey;
use orbit_proto::server_binary::Server;
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE, ROLES, action, rpc};
use serde_json::{Value, json};
use uuid::Uuid;

/// node.add: bootstraps the node over SSH (the node's key, login user, agent unit), waits for the agent's first heartbeat
/// with its seal key, sends `node.setup`, then `role.add` for each role not yet active. It is one whole action in
/// steps, as Orbit's enrollment: the bootstrap and `node.setup` are recorded when they finish, and a node.add that
/// runs again after a Hub restart skips them. So it never logs in over SSH again once the bootstrap finished (after
/// `node.setup` with `harden_ssh` root may no longer log in), never replaces the key the agent runs with, and
/// waits for the role install in flight under the order id it had. When it fails, every role it did not install is
/// marked `failed`. A failure before check-in also revokes the node's own and WireGuard keys. The recorded seal key or a finished
/// setup proves check-in across restarts, so the first heartbeat deadline does not apply after either is recorded.
pub async fn node_add(
    state: AppState,
    target: Target,
    started: DateTime<Utc>,
    check_in_deadline: DateTime<Utc>,
) -> JobResult {
    let name = target.name.clone();
    let roles = target.roles.clone();
    let is_serving = state.is_serving_node(&name);
    let mut joined = false;
    let res = add_node(&state, target, started, check_in_deadline, &mut joined).await;
    if res.is_ok() {
        crate::extensions::node_converged(&name).await;
    } else {
        let revoked = crate::db::transaction(async |_| {
            db::fail_pending_roles(&name, &roles).await?;
            // Presence intake can commit a check-in as the wait expires. Check under the same transaction as
            // revocation so only one of the two writes can win.
            if joined || db::node_seal_key(&name).await?.flatten().is_some() {
                return Ok(false);
            }
            if is_serving {
                db::revoke_unjoined_serving_node(&name).await
            } else {
                db::revoke_unjoined_node(&name).await
            }
        })
        .await
        .map_err(db_err)?;
        if revoked {
            state.presence.forget(&name);
            state.node_states.forget(&name);
            crate::bus_link::changed(&state, "a node that never joined").await;
            if !is_serving {
                crate::vpn::refresh(&state).await;
            }
        }
    }
    res
}

/// The node.add steps a resumed node.add skips.
const BOOTSTRAP_STEP: &str = "bootstrap";
const SETUP_STEP: &str = "setup";

async fn add_node(
    state: &AppState,
    target: Target,
    started: DateTime<Utc>,
    check_in_deadline: DateTime<Utc>,
    joined: &mut bool,
) -> JobResult {
    let name = target.name.clone();
    let operation = current_operation().ok_or("node.add runs inside an Operation")?;
    let saved_setup = db::operation_step(operation, SETUP_STEP)
        .await
        .map_err(db_err)?;
    *joined = saved_setup.is_some();
    let mut node = load_node(&name)
        .await?
        .ok_or_else(|| format!("node {name} was removed"))?;
    *joined |= node.seal_key.is_some();
    let dispatch = if *joined {
        RoleDispatch::Resume
    } else {
        RoleDispatch::RequireOnline
    };
    let bootstrap = match db::operation_step(operation, BOOTSTRAP_STEP)
        .await
        .map_err(db_err)?
    {
        Some(done) => done,
        None if *joined => {
            return Err(JobError::coded(
                "node.add",
                "check-in recorded without SSH bootstrap",
            ));
        }
        None => bootstrap_node(state, &target, operation).await?,
    };
    let is_serving = state.is_serving_node(&name);
    if !*joined {
        // A restart can leave the step committed before the hub has authorized the peer.
        if !is_serving
            && (node.wireguard_public_key.is_some()
                || bootstrap.result["output"]["wireguard_public_key"].is_string())
        {
            crate::vpn::publish_hub_changed(state).await?;
        }
        let keyed_at = bootstrap.result["keyed_at"]
            .as_str()
            .and_then(|t| t.parse::<DateTime<Utc>>().ok())
            .ok_or_else(|| JobError::coded("node.add", "the recorded bootstrap has no key time"))?;
        node = cancel::wait(async {
            Ok(wait_for_first_heartbeat(state, &name, keyed_at, check_in_deadline).await?)
        })
        .await?;
        *joined = true;
    }
    if !node.agent {
        db::activate_adopted_agent(&name).await.map_err(db_err)?;
        node.agent = true;
    }
    let heartbeat = Utc::now();
    let setup = match saved_setup {
        Some(done) => done.result,
        None => {
            let params = node_setup_params(
                &target.login_user,
                state.bootstrap.login_key(),
                target.harden_ssh,
            )
            .await?;
            let out = send_action(state, &name, action::NODE_SETUP, params)
                .await
                .map_err(|e| e.map_message(|text| format!("node.setup: {text}")))?;
            db::put_operation_step(operation, SETUP_STEP, &out, Utc::now())
                .await
                .map_err(db_err)?;
            out
        }
    };
    register_agent_tool(&name, &bootstrap.result["output"]).await?;
    // An active role finished before a restart; each other requested role is sent under its own step, so a role
    // install still in flight is waited for and never answered with another role's result. Only this node.add's
    // own target roles are touched.
    for role in target.roles.iter().filter(|role| {
        !node
            .roles
            .iter()
            .any(|r| r.role == **role && r.status == "active")
    }) {
        apply_role(state, &name, role, dispatch).await?;
    }
    let vpn = if is_serving {
        json!({"skipped": "vpn.peer_unmanaged"})
    } else {
        db::transaction(async |_| crate::vpn::adopt_peer(&name).await)
            .await
            .map_err(db_err)?;
        crate::vpn::converge_node(state, &name, crate::vpn::PeerConverge::Full).await?
    };
    let ms = |at: DateTime<Utc>| (at - started).num_milliseconds();
    Ok(json!({
        "version": node.version,
        "bootstrap": bootstrap.result["output"],
        "setup": setup,
        "roles_added": target.roles,
        "vpn": vpn,
        "timings_ms": {"bootstrap": ms(bootstrap.done_at), "first_heartbeat": ms(heartbeat)},
    }))
}

/// Waits for the presence put that admits the node under the key this bootstrap issued.
async fn wait_for_first_heartbeat(
    state: &AppState,
    node: &str,
    keyed_at: DateTime<Utc>,
    deadline: DateTime<Utc>,
) -> Result<db::Node, String> {
    let mut changes = state.presence.changes();
    let until = tokio::time::Instant::now() + (deadline - Utc::now()).to_std().unwrap_or_default();
    loop {
        changes.mark_unchanged();
        let record = load_node(node)
            .await?
            .ok_or_else(|| format!("node {node} was removed"))?;
        if record.seal_key.is_some()
            && state.presence.is_online(node)
            && state
                .presence
                .last_seen(node)
                .is_some_and(|at| at >= keyed_at)
        {
            return Ok(record);
        }
        if tokio::time::timeout_at(until, changes.changed())
            .await
            .is_err()
        {
            return Err(format!(
                "no heartbeat from node {node} within {}s",
                state.node_add_timeout.num_seconds()
            ));
        }
    }
}

/// The SSH step: issues the node's key (the seed lives only in this call and the node's file) and runs the
/// bootstrap. Stores the key, any WireGuard public key and the finished step together. The agent retries the bus
/// until its key is stored and the hub accepts the peer. Resumed operations reuse the stored keys.
async fn bootstrap_node(
    state: &AppState,
    target: &Target,
    operation: Uuid,
) -> Result<db::OperationStep, crate::operations::JobError> {
    // The enrollment took the key of an earlier one away. The login below can take minutes.
    crate::bus_link::changed(state, "a node that enrolls again").await;
    let wireguard_peer = if state.is_serving_node(&target.name) {
        None
    } else {
        crate::vpn::bootstrap_peer_input(&target.name).await?
    };
    let resolved_agent = match state.hooks.resolve_bootstrap_agent {
        Some(resolve) => resolve(state).await.map_err(|error| {
            JobError::coded(
                "node.bootstrap_failed",
                format!("resolve agent release: {error}"),
            )
        })?,
        None => None,
    };
    let key = NodeKey::generate().map_err(|error| {
        JobError::from(format!("make the node's key: {error}")).with_code("node.bootstrap_failed")
    })?;
    let mut output = state
        .bootstrap
        .run(
            target,
            &key.seed(),
            wireguard_peer.as_ref(),
            resolved_agent.as_ref().map(|resolved| &resolved.agent),
        )
        .await
        .map_err(|error| {
            JobError::from(format!("bootstrap over SSH: {error}"))
                .with_code("node.bootstrap_failed")
        })?;
    if let Some(resolved) = resolved_agent {
        output["binary_sha256"] = json!(resolved.agent.sha256);
        if let Some(commit) = resolved.commit {
            output["agent_commit"] = json!(commit);
        }
        if let Some(sha256) = resolved.tarball_sha256 {
            if let Some(url) = resolved.release_url {
                output["release"] = json!(db::tools::Release {
                    url,
                    sha256: sha256.clone(),
                    source: db::tools::AGENT_PACKAGE.into(),
                    unit: None,
                    manifest: None,
                });
            }
            output["tarball_sha256"] = json!(sha256);
        }
    }
    let keyed_at = Utc::now();
    let done = db::OperationStep {
        result: json!({"output": output, "keyed_at": keyed_at.to_rfc3339()}),
        done_at: keyed_at,
    };
    crate::db::transaction(async |_| {
        db::set_node_key(&target.name, &key.public()).await?;
        if !state.is_serving_node(&target.name)
            && let Some(key) = done.result["output"]["wireguard_public_key"].as_str()
        {
            crate::vpn::record_bootstrap_key(&target.name, key).await?;
        }
        db::put_operation_step(operation, BOOTSTRAP_STEP, &done.result, done.done_at).await
    })
    .await
    .map_err(db_err)?;
    // The node's seal key is gone; its next presence put records the one its agent holds now.
    state.presence.forget(&target.name);
    // Its agent may connect from now on.
    crate::bus_link::changed(state, "a new node").await;
    Ok(done)
}

async fn register_agent_tool(node: &str, output: &Value) -> Result<(), JobError> {
    use db::tools::{self, AGENT_PACKAGE, ORBIT_MANAGER};
    let (Some(commit), Some(binary_sha256), Some(release)) = (
        output["agent_commit"].as_str(),
        output["binary_sha256"].as_str(),
        output.get("release"),
    ) else {
        return Ok(());
    };
    let release = serde_json::from_value(release.clone())
        .map_err(|_| JobError::coded("node.bootstrap_failed", "invalid agent release pin"))?;
    db::transaction(async |_| {
        let now = Utc::now();
        let tool = match tools::find(node, ORBIT_MANAGER, AGENT_PACKAGE).await? {
            // Admission creates an unversioned record. Fill it once, preserving any existing pin.
            Some(tool) if tool.release.is_none() && tool.desired_version.is_none() => {
                tools::set_intent(
                    tool.id,
                    Some(commit),
                    None,
                    Some(&release),
                    "installed",
                    now,
                )
                .await?;
                tool
            }
            Some(_) => return Ok(()),
            None => {
                tools::insert(
                    &tools::NewTool {
                        node,
                        manager: ORBIT_MANAGER,
                        package: AGENT_PACKAGE,
                        desired_version: Some(commit),
                        version_constraint: None,
                        apt_repository_id: None,
                        release: Some(&release),
                        status: "installed",
                        installed_version: Some(commit),
                        owned: true,
                    },
                    now,
                )
                .await?
            }
        };
        let installed_version = tool.installed_version.as_deref().unwrap_or(commit);
        tools::set_installed(tool.id, Some(installed_version), Some(binary_sha256), now).await
    })
    .await
    .map_err(|error| db_err(error).into())
}

/// Builds `node.setup` params with the Hub's SSH login key and stored Fleet Root CA PEM.
pub async fn node_setup_params(
    login_user: &str,
    login_key: &str,
    harden_ssh: bool,
) -> Result<Value, JobError> {
    let mut params =
        json!({"login_user": login_user, "public_key": login_key, "harden_ssh": harden_ssh});
    if let Some(root) = db::pki::root().await.map_err(db_err)? {
        params["fleet_root_ca"] = json!(root.certificate);
    }
    Ok(params)
}

/// node.role_add: the agent acknowledges `role.add`; the role becomes active, or failed.
pub async fn role_add(state: AppState, node: String, role: String) -> JobResult {
    apply_role(&state, &node, &role, RoleDispatch::RequireOnline).await
}

#[derive(Clone, Copy)]
enum RoleDispatch {
    RequireOnline,
    /// The bus can deliver a resumed enrollment order even if the live presence view is empty.
    Resume,
}

/// Sends `role.add` (always with the node's full [`orbit_proto::RoleSettings`], `{}` when empty, and the node's PKI
/// when it serves sites, [`crate::pki::for_roles`];
/// for `websocket`, also configures the Instance listener;
/// for a role that makes the Instance bridge, also binds the node's services to it ([`rebind_bridge`])),
/// then records the role `active` on success or `failed` if any step fails. The Hub's role under its other name is a
/// rename: `active` replaces the row it had, and a failure leaves that row as it was.
async fn apply_role(state: &AppState, node: &str, role: &str, dispatch: RoleDispatch) -> JobResult {
    let outcome: JobResult = async {
        if matches!(dispatch, RoleDispatch::RequireOnline) {
            require_online(state, node)
                .await
                .map_err(|e| e.map_message(|text| format!("role {role}: {text}")))?;
        }
        let mut out = install_role(state, node, role).await?;
        if role == "websocket"
            && let Some(apply_websocket) = state.hooks.apply_websocket
        {
            let registry = apply_websocket(state.clone(), node.to_owned())
                .await
                .map_err(|e| {
                    e.map_message(|text| format!("websocket listener on {node}: {text}"))
                })?;
            match out.as_object_mut() {
                Some(map) => {
                    map.insert("registry".into(), registry);
                }
                None => out = json!({"role": out, "registry": registry}),
            }
        }
        app_role_added(state, node, role, &mut out).await?;
        Ok(out)
    }
    .await;
    let now = Utc::now();
    let recorded = match &outcome {
        Ok(_) => db::set_role(node, role, "active", now).await,
        Err(_) => db::fail_role_add(node, role, now).await,
    };
    recorded.map_err(db_err)?;
    if outcome.is_ok() && role == "app-dev" {
        orbit_hub_core::extensions::reconcile_enabled_runtimes().await;
    }
    outcome
}

/// What every install of an app role does once the agent installed it on `node`: a role that makes the Instance bridge
/// binds the node's services to it (`bridge` in `out`), and `mail-dev` publishes the fleet's Mailpit.
pub async fn app_role_added(
    state: &AppState,
    node: &str,
    role: &str,
    out: &mut Value,
) -> Result<(), JobError> {
    rebind_bridge_into(state, node, role, out).await?;
    if role == development_mail::ROLE
        && let Some(publish_mailpit) = state.hooks.publish_mailpit
    {
        let record = load_node(node).await?.ok_or("node was removed")?;
        publish_mailpit(state, &record).await?;
    }
    Ok(())
}

/// What every removal of an app role does once the agent removed it from `node`, before the role's record goes:
/// `mail-dev` withdraws the fleet's Mailpit, and `app-dev` the node's own from before it.
pub async fn app_role_removed(
    state: &AppState,
    node: &str,
    role: &str,
    out: &Value,
) -> Result<(), JobError> {
    if [development_mail::ROLE, "app-dev"].contains(&role)
        && let Some(withdraw_mailpit) = state.hooks.withdraw_mailpit
    {
        withdraw_mailpit(state, node, role, out).await?;
    }
    Ok(())
}

/// For a role that makes the Instance bridge, binds the node's services to the bridge as it is now and adds what
/// changed to `out` as `bridge`.
pub async fn rebind_bridge_into(
    state: &AppState,
    node: &str,
    role: &str,
    out: &mut Value,
) -> Result<(), JobError> {
    if BRIDGE_ROLES.contains(&role)
        && let Some(rebind_bridge) = state.hooks.rebind_bridge
    {
        let rebound = rebind_bridge(state, node).await?;
        match out.as_object_mut() {
            Some(map) => {
                map.insert("bridge".into(), rebound);
            }
            None => *out = json!({"role": out.take(), "bridge": rebound}),
        }
    }
    Ok(())
}

/// Installs the role with the destination node's settings and PKI.
pub async fn install_role(state: &AppState, node: &str, role: &str) -> JobResult {
    install_role_step(state, node, role, role).await
}

/// [`install_role`] as the job's step `step`: a job that installs the same role twice, such as a `dns` relocation
/// that hands port 53 over once the zone is there, gives each send its own order id.
pub async fn install_role_step(state: &AppState, node: &str, role: &str, step: &str) -> JobResult {
    let Some(record) = load_node(node).await? else {
        return Err(format!("role {role}: node was removed").into());
    };
    let mut params = json!({"role": role, "settings": record.settings});
    // An app role installs the PHP and Bun minors the node's Instances run, and the approved provider CLIs before its
    // first agent work.
    if orbit_hub_core::converge::APP_ROLES.contains(&role) {
        if let Some(set) = orbit_hub_core::db::provider_approval::of(node)
            .await
            .map_err(|e| format!("role {role}: {e}"))?
        {
            params["provider_clis"] = json!(set);
        }
        params["runtimes"] = json!(
            orbit_hub_core::db::instances::node_runtimes(node)
                .await
                .map_err(|e| format!("role {role}: {e}"))?
        );
    }
    // A development node takes the fleet's Mailpit with `app-dev`.
    if role == "app-dev"
        && let Some(target) = development_mail::target()
            .await
            .map_err(|e| format!("role {role}: {e}"))?
    {
        params["mail_target"] = json!(target);
    }
    // The role being added counts: its Caddy needs the PKI from its first install.
    let roles = record
        .roles
        .iter()
        .filter(|r| r.status != "removing")
        .map(|r| r.role.as_str())
        .chain([role]);
    if let Some(pki) = crate::pki::for_roles(node, roles, &state.domain_suffix)
        .await
        .map_err(|e| format!("role {role}: {e}"))?
    {
        params["pki"] = json!(pki);
    }
    // The bus server's certificate, made here: the root's key never leaves the Hub.
    if role == orbit_proto::BUS_ROLE {
        params["bus"] = orbit_hub_core::bus_role::params(state, &record)
            .await
            .map_err(|e| format!("role {role}: {e}"))?;
    }
    // `dns` installs with the destination's own `orbit-dns` pin, so a cold DNS-only install moves port 53 to the
    // service at once; without a verified build the node keeps its in-process private DNS.
    if role == "dns"
        && let Some(server_pin) = state.hooks.server_pin
        && let Some(pin) = server_pin(state, Server::Dns, node).await
    {
        params["dns"] = json!(pin);
    }
    send_step(state, node, action::ROLE_ADD, step, params)
        .await
        .map_err(|e| e.map_message(|text| format!("role {role}: {text}")))
}

/// The roles whose install makes the node's Instance bridge.
const BRIDGE_ROLES: [&str; 2] = ["app-dev", "app-prod"];

/// The `role.remove` params: with `purge`, the agent also deletes the data the role keeps.
pub fn role_remove_params(role: &str, purge: bool) -> Value {
    json!({"role": role, "purge": purge})
}

/// Whether an error from `send_action(ROLE_REMOVE)` is a refusal before the agent changed anything
/// on the host, so restoring the role's previous status is safe. Any other failure (a mid-removal
/// step failure such as `caddy-reload`, or a send timeout / bus error where the agent may have
/// stopped services or deleted files) leaves the host partially removed and must mark the role
/// `failed` and drop its routing record.
pub fn role_remove_unchanged_refusal(error: &str) -> bool {
    const CODES: &[&str] = &[
        "instance.host_busy",
        "host.lock_busy",
        "websocket.removal_refused",
    ];
    const PHRASES: &[&str] = &[
        "seal the order for node ",
        "order expired before the node ran it",
        "the order's params do not open with this node's seal key",
        "unknown action kind:",
        "params.role is required",
        "unknown role:",
        "params.purge must be a boolean",
    ];
    CODES.iter().any(|code| {
        error.starts_with(code)
            || error.contains(&format!(": {code}:"))
            || error.contains(&format!(" {code}:"))
            || error.contains(&format!("\n{code}:"))
    }) || PHRASES.iter().any(|phrase| error.contains(phrase))
}

/// node.role_remove: the agent acknowledges `role.remove`; then the role is deleted. Refusals
/// before contact (`role_refusal`, `require_online`, missing seal key) and agent refusals before
/// any host change (`instance.host_busy`, `host.lock_busy`, expired/unopened orders, invalid
/// params) restore the role's `previous` status. Any other failure marks the role `failed` and
/// deletes its routing record (`websocket_nodes` for `websocket`), matching Orbit's
/// `NodeRoleRemovalProjection`. Removing a role that makes the Instance bridge then binds the node's services to the
/// bridge as it is now ([`rebind_bridge`]).
pub async fn role_remove(
    state: AppState,
    node: String,
    role: String,
    purge: bool,
    previous: String,
) -> JobResult {
    let refused = db::node_removal::role_refusal(&node, &role)
        .await
        .map_err(db_err)?
        .map(|r| JobError::coded(r.code, r.message));
    let ready = match refused {
        Some(refused) => Err(refused),
        None => match require_online(&state, &node).await {
            Ok(()) => match db::node_seal_key(&node).await.map_err(db_err)? {
                None => Err(format!("node {node} not found").into()),
                Some(None) => Err(orbit_hub_core::operations::never_checked_in(&node).into()),
                Some(Some(_)) => Ok(()),
            },
            Err(e) => Err(e),
        },
    };
    let (res, unchanged) = match ready {
        Ok(()) => {
            let params = role_remove_params(&role, purge);
            let res = send_action(&state, &node, action::ROLE_REMOVE, params).await;
            let unchanged =
                matches!(&res, Err(err) if role_remove_unchanged_refusal(err.message()));
            (res, unchanged)
        }
        Err(e) => (Err(e), true),
    };
    let res = match res {
        Ok(out) => app_role_removed(&state, &node, &role, &out)
            .await
            .map(|()| out),
        res => res,
    };
    match &res {
        Ok(_) => db::delete_role(&node, &role).await.map_err(db_err)?,
        Err(_) if unchanged => db::set_role(&node, &role, &previous, Utc::now())
            .await
            .map_err(db_err)?,
        Err(_) => db::fail_role_removal(&node, &role, Utc::now())
            .await
            .map_err(db_err)?,
    }
    let mut out = res?;
    // The bridge may be gone: the node's services stop binding an address that no longer exists.
    if BRIDGE_ROLES.contains(&role.as_str())
        && let Some(rebind_bridge) = state.hooks.rebind_bridge
    {
        let rebound = rebind_bridge(&state, &node).await?;
        match out.as_object_mut() {
            Some(map) => {
                map.insert("bridge".into(), rebound);
            }
            None => out = json!({"role": out, "bridge": rebound}),
        }
    }
    Ok(out)
}

/// The steps a resumed removal skips. The agent answered that it can leave; it was told that this is recorded, and leaves; the
/// node's record is gone. A step is recorded once, so each has a name of its own.
const PREPARED: &str = "node.remove";
const CONFIRMED: &str = "node.remove.confirmed";
const DELETED: &str = "node.deleted";

/// Roles protected from node removal on checked-in nodes (the Hub's role under either name, `vpn` and its `dns`).
const PROTECTED_NODE_ROLES: &[&str] = &[HUB_ROLE, LEGACY_HUB_ROLE, "vpn", "dns"];

fn role_remove_step(role: &str) -> String {
    format!("role.remove.{role}")
}

/// Every non-protected role assigned to a node (in any status, including `failed`, matching
/// Orbit's `NodeRemovalPlan::build`) to remove on the host before `node.remove`, in Orbit's
/// canonical role order (matching [`crate::converge::plan`]).
fn removal_roles(roles: &[db::Role]) -> Vec<String> {
    ROLES
        .iter()
        .filter(|role| {
            !PROTECTED_NODE_ROLES.contains(*role)
                && roles.iter().any(|assigned| assigned.role == **role)
        })
        .map(|role| (*role).to_owned())
        .collect()
}

/// node.remove: checks Orbit's removal guards again and claims the node in one transaction, so no record can be placed
/// on it from then on. Without `offline`, it claims every non-protected assigned role (`removing`), removes each on
/// the online agent in Orbit's role order (each under its own resumable step and stable order id
/// `<op>.role.remove.<role>`, deleting the role and its `websocket_nodes` row in one transaction with its step
/// record once `role.remove` succeeds), and then sends `node.remove` (which stops the agent itself). An offline node
/// refuses with `node.unreachable`; a failure after claiming leaves already-removed roles deleted, marks every
/// remaining claimed role `failed` (matching Orbit's `NodeRemovalRecords::fail`), frees the claim, and keeps the node.
/// On success, the node is deleted with its own configuration. A Hub that restarts goes on after the last step it recorded.
pub async fn node_remove(state: AppState, node: String, offline: bool) -> JobResult {
    let out = match load_step(DELETED).await? {
        Some(done) => done,
        None => remove_node(&state, &node, offline).await?,
    };
    crate::extensions::node_removed(&node).await;
    state.presence.forget(&node);
    state.node_states.forget(&node);
    state.artifacts.forget_node(&node);
    crate::vpn::refresh(&state).await;
    Ok(out)
}

/// Whether the current removal came so far that the node may be gone, and nothing is checked with it any more.
pub async fn removal_prepared() -> Result<bool, String> {
    Ok(load_step(PREPARED).await?.is_some() || load_step(DELETED).await?.is_some())
}

/// Has the node's agent leave, ends its identity and deletes its record.
async fn remove_node(state: &AppState, node: &str, offline: bool) -> JobResult {
    let Some(record) = load_node(node).await? else {
        return Err(format!("node {node} not found").into());
    };
    if let Some(refused) = db::node_removal::claim(node, offline, Utc::now())
        .await
        .map_err(db_err)?
    {
        return Err(JobError::coded(refused.code, refused.message));
    }
    let (agent, roles_removed) = if offline {
        (None, Vec::new())
    } else {
        let roles_to_remove = removal_roles(&record.roles);
        match remove_online_node(state, node, &roles_to_remove).await {
            Ok((agent, roles_removed)) => (Some(agent), roles_removed),
            Err(e) => {
                crate::db::transaction(async |_| {
                    db::fail_removing_roles(node, &roles_to_remove).await?;
                    db::node_removal::release(node).await
                })
                .await
                .map_err(db_err)?;
                return Err(e);
            }
        }
    };
    // It is gone only once its key opens nothing any more. A failure leaves the record, so that the request can be repeated.
    if let Err(error) = end_identity(state, node).await {
        db::node_removal::release(node).await.map_err(db_err)?;
        return Err(error);
    }
    let out = json!({
        "contacted": agent.is_some(),
        "agent": agent,
        "roles_removed": roles_removed,
    });
    db::transaction(async |_| {
        db::node_removal::delete(node, offline).await?;
        record_step(DELETED, &out)
            .await
            .map_err(laravel::Error::msg)
    })
    .await
    .map_err(db_err)?;
    Ok(out)
}

/// Takes the node's key away and waits until the message bus cut it off.
async fn end_identity(state: &AppState, node: &str) -> Result<(), JobError> {
    db::node_removal::end_identity(node).await.map_err(db_err)?;
    crate::bus_link::revoked(state, node)
        .await
        .map_err(|error| JobError::coded(error.code, error.message))
}

/// How long the Hub tries to tell an agent that its removal is recorded.
const CONFIRM_REMOVAL: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
        2
    } else {
        60
    });

/// Has the agent on `node` leave: it checks that it can, the Hub records its answer, and only then the agent is told to stop
/// and delete what it holds. So an answer that is lost on its way is still at the node when the Hub asks again.
/// One that never heard that it may leave goes on, with its key: the removal failed, and can be asked for again.
async fn remove_agent(state: &AppState, node: &str, params: Value) -> JobResult {
    let out = match load_step(PREPARED).await? {
        Some(done) => done,
        None => {
            require_node_remove_online(state, node).await?;
            let out = send_step(state, node, action::NODE_REMOVE, "agent", params).await?;
            record_step(PREPARED, &out).await?;
            out
        }
    };
    if load_step(CONFIRMED).await?.is_some() {
        return Ok(out);
    }
    let removal = rpc::ConfirmRemoval {
        order: orbit_hub_core::operations::step_order_id(action::NODE_REMOVE, "agent"),
    };
    let told = async {
        while let Err(error) = orbit_hub_core::operations::call(state, node, &removal).await {
            tracing::warn!(%node, %error, "the agent does not know yet that its removal is recorded");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    };
    tokio::time::timeout(CONFIRM_REMOVAL, told)
        .await
        .map_err(|_| {
            JobError::coded(
                "node.removal_unconfirmed",
                "The agent did not answer that it leaves, so the Node keeps its record and key. Repeat the request, or remove a Node that is gone with offline and force.",
            )
        })?;
    record_step(CONFIRMED, &json!({})).await?;
    Ok(out)
}

async fn remove_online_node(
    state: &AppState,
    node: &str,
    roles_to_remove: &[String],
) -> Result<(Value, Vec<String>), JobError> {
    let operation = current_operation();
    let mut pending_roles = Vec::with_capacity(roles_to_remove.len());
    for role in roles_to_remove {
        let step = role_remove_step(role);
        let already_done = match operation {
            Some(op) => db::operation_step(op, &step)
                .await
                .map_err(db_err)?
                .is_some(),
            None => false,
        };
        if !already_done {
            pending_roles.push(role.clone());
        }
    }
    if !pending_roles.is_empty() {
        require_node_remove_online(state, node).await?;
        let now = Utc::now();
        crate::db::transaction(async |_| {
            for role in &pending_roles {
                db::set_role(node, role, "removing", now).await?;
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
    }
    for role in &pending_roles {
        let step = role_remove_step(role);
        require_node_remove_online(state, node).await?;
        let out = send_step(
            state,
            node,
            action::ROLE_REMOVE,
            role,
            role_remove_params(role, false),
        )
        .await?;
        app_role_removed(state, node, role, &out).await?;
        crate::db::transaction(async |_| {
            db::delete_role(node, role).await?;
            if let Some(op) = operation {
                db::put_operation_step(op, &step, &out, Utc::now()).await?;
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
    }
    let agent = remove_agent(state, node, json!({})).await?;
    // Roles deleted before a Hub restart are no longer in `node_roles`, so include any role
    // whose `role.remove.<role>` step is recorded on this Operation.
    let roles_removed = match operation {
        Some(op) => {
            let mut removed = Vec::new();
            for role in ROLES {
                if PROTECTED_NODE_ROLES.contains(role) {
                    continue;
                }
                if roles_to_remove.iter().any(|r| r == role)
                    || db::operation_step(op, &role_remove_step(role))
                        .await
                        .map_err(db_err)?
                        .is_some()
                {
                    removed.push((*role).to_owned());
                }
            }
            removed
        }
        None => roles_to_remove.to_vec(),
    };
    Ok((agent, roles_removed))
}

async fn require_node_remove_online(state: &AppState, node: &str) -> Result<(), JobError> {
    match online(state, node).await? {
        Some(true) => Ok(()),
        _ if state.is_serving_node(node) => Err(JobError::coded(
            "node.unreachable",
            "The Node does not answer.",
        )),
        _ => Err(JobError::coded(
            "node.unreachable",
            "The Node does not answer. Remove it with offline and force.",
        )),
    }
}

/// `node.agent_remove`: contacts Orbit Agent on the serving host with `node.remove`
/// (`remove_firewall: true`) so it stops itself, removes its unit/env/nkey/state and deletes its
/// `inet <prefix>_firewall` table, then returns the serving host's record to agentless while
/// keeping its WireGuard key/IP, roles, and access grants intact.
pub async fn node_agent_remove(state: AppState, node: String) -> JobResult {
    if !state.is_serving_node(&node) {
        return Err(JobError::coded(
            "node.not_serving_host",
            "Only the Hub's serving host can return to agentless; use node:remove for other Nodes.",
        ));
    }
    let Some(record) = load_node(&node).await? else {
        return Err(format!("node {node} not found").into());
    };
    // An agent that left already is not asked for again.
    if load_step(CONFIRMED).await?.is_none() && (!record.agent || record.platform != "linux") {
        return Err(JobError::coded(
            "node.executor_unavailable",
            "This Node runs no agent to remove.",
        ));
    }
    let left = online(&state, &node).await? != Some(true)
        && db::node_removal::agent_left_unheard(&node)
            .await
            .map_err(db_err)?;
    let agent = if left {
        Value::Null
    } else {
        remove_agent(&state, &node, json!({"remove_firewall": true})).await?
    };
    db::return_node_to_agentless(&node).await.map_err(db_err)?;
    state.presence.forget(&node);
    state.node_states.forget(&node);
    crate::bus_link::revoked(&state, &node)
        .await
        .map_err(|error| JobError::coded(error.code, error.message))?;
    Ok(json!({ "agent": agent }))
}

/// `node.pool_expand`: expands an Incus-managed file-backed Btrfs pool online on `node`, then
/// updates `RoleSettings.release_pool_size` when expanding `<prefix>-releases` so future
/// `node:converge` stays in sync.
pub async fn node_pool_expand(state: AppState, node: String, pool: String, size: u64) -> JobResult {
    require_online(&state, &node).await?;
    let params = serde_json::to_value(orbit_proto::storage::PoolExpandRequest {
        pool: Some(pool),
        size,
    })
    .map_err(|err| format!("encode pool expand params: {err}"))?;
    let out = send_action(&state, &node, action::NODE_POOL_EXPAND, params).await?;
    let result: orbit_proto::storage::PoolExpandResult = serde_json::from_value(out.clone())
        .map_err(|err| format!("invalid pool expand result from agent: {err}"))?;
    let release_pool = format!("{}-releases", state.name_prefix);
    if result.pool == release_pool {
        db::transaction(async |_| {
            if let Some(record) = db::get_node(&node).await? {
                let mut settings = record.settings;
                if settings.release_pool_size != Some(result.new_size_bytes) {
                    settings.release_pool_size = Some(result.new_size_bytes);
                    db::node_settings::set_settings(&node, &settings).await?;
                }
            }
            Ok(())
        })
        .await
        .map_err(db_err)?;
    }
    Ok(out)
}
