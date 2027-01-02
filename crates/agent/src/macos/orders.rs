//! The Hub's orders on a Mac, whatever brings them: JetStream or the message bus ([`super::ways`]). Both ways share one [`InFlight`] and one journal, so an order that comes over both runs once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_agent::Uplink;
use orbit_agent::conn_guest::IssueParams;
use orbit_agent::lane::Lane;
use orbit_agent_tools::agent_install::{self, launchd, swap};
use orbit_proto::bulk::{Carrier, HUB_KEY_PARAM};
use orbit_proto::host_link::DevicesOrder;
use orbit_proto::jetstream::with_progress_ack;
use orbit_proto::{ActionError, ActionResult, Order, action, hub_url, rpc, tool_pins};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::app_permissions::AppPermissions;
use super::clones::{conn_guest, vmpal_run_as};
use super::context::{MacContext, journal_dir};
use super::wireguard::WireGuardManager;
use super::{
    ai_forwarder, app_install, app_sign, config, host, ios_delivery, metrics,
    remote_control_terminal, vmpal,
};
use crate::credentials;
use crate::journal::Journal;
use crate::orders::{ClaimBusy, OrderDelivery, OrderHandler, should_stop_self};

#[derive(Deserialize)]
pub(super) struct ToolOrderParams {
    #[serde(default)]
    pub(super) id: Option<i64>,
    pub(super) manager: String,
    pub(super) package: String,
    /// An exact version to install, for a manager that pins ([`tool_pins::macos_pins_exact_version`]).
    #[serde(default)]
    pub(super) desired_version: Option<String>,
    /// Whether Orbit installed or adopted the package. An older Hub leaves it out for the Tools it owns.
    #[serde(default = "owned_when_unset")]
    pub(super) package_owned: bool,
    /// For the `agent` manager: the pinned tarball `{url, sha256, source}` ([`orbit_agent_tools::tarball`]).
    #[serde(default)]
    pub(super) release: Option<Value>,
    /// The Hub writes it only for the Mac's Simulators, not for a caller. It follows the console like the services do.
    #[serde(default)]
    pub(super) devices: bool,
}

fn owned_when_unset() -> bool {
    true
}

#[derive(Deserialize)]
struct ConvergeParams {
    #[serde(default)]
    tools: Vec<ToolOrderParams>,
}

/// One package manager write at a time: Homebrew and the registry managers hold their own locks, and a concurrent write
/// would fail on them. Other orders, such as `ping` and `node.remove`, run beside a long write.
static TOOL_WRITES: Mutex<()> = Mutex::new(());

fn tool_writes() -> std::sync::MutexGuard<'static, ()> {
    TOOL_WRITES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn supported_macos_manager(manager: &str) -> bool {
    matches!(
        manager,
        "brew"
            | "brew-cask"
            | "mas"
            | "composer"
            | "bun"
            | "vp"
            | "uv"
            | "cargo"
            | "pnpm"
            | "npm"
            | agent_install::MANAGER
            | agent_install::ORBIT_MANAGER
    )
}

fn is_agent_tool_order(p: &ToolOrderParams) -> bool {
    agent_install::is_agent_target(&p.manager, &p.package)
}

/// The agent Tool's input as the shared agent install reads it.
fn agent_input(p: &ToolOrderParams) -> Result<orbit_agent_tools::ToolInput, ActionError> {
    serde_json::from_value(json!({
        "id": p.id.and_then(|id| u64::try_from(id).ok()),
        "manager": p.manager,
        "package": p.package,
        "desired_version": p.desired_version,
        "package_owned": p.package_owned,
        "release": p.release,
    }))
    .map_err(|err| ActionError::coded("tool.release_invalid", format!("invalid agent Tool: {err}")))
}

/// Installs or updates the agent Tool: builds the pinned version next to the running one and prepares its swap, which
/// the order consumer starts once the receipt is stored ([`MacOrderHandler::on_settled`]).
fn agent_write(ctx: &MacContext, p: &ToolOrderParams) -> Result<Value, ActionError> {
    let input = agent_input(p)?;
    let mut out = agent_install::write(&ctx.agent_node(), &input).map_err(ActionError::from)?;
    if let Some(id) = p.id {
        out["id"] = json!(id);
    }
    Ok(out)
}

fn unsupported_manager(manager: &str) -> ActionError {
    ActionError::coded(
        "node.unsupported_platform",
        format!("unsupported macOS tool manager: {manager}"),
    )
}

/// The pinned version of a write, checked before anything runs.
fn checked_pin(p: &ToolOrderParams) -> Result<Option<&str>, ActionError> {
    let Some(version) = p.desired_version.as_deref() else {
        return Ok(None);
    };
    if !tool_pins::macos_pins_exact_version(&p.manager) {
        return Err(ActionError::coded(
            "validation.failed",
            format!(
                "{} does not install an exact version on macOS; desired_version {version} is refused",
                p.manager
            ),
        ));
    }
    if !tool_pins::valid_exact_version(version) {
        return Err(ActionError::coded(
            "validation.failed",
            format!("desired_version {version} is not an exact version"),
        ));
    }
    Ok(Some(version))
}

/// The outcome of a write from the versions before and after it. A pinned write must leave exactly the pin.
fn write_outcome(
    package: &str,
    pin: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<&'static str, ActionError> {
    if let Some(pin) = pin
        && after != Some(pin)
    {
        return Err(ActionError::coded(
            "tool.installed_version_mismatch",
            format!(
                "{package} is {} after the write, not the pinned {pin}",
                after.unwrap_or("not installed")
            ),
        ));
    }
    Ok(if before.is_some() && before == after {
        "unchanged"
    } else {
        "applied"
    })
}

pub(super) fn apply_tool_write(
    permissions: &AppPermissions,
    primary_user: Option<&str>,
    p: &ToolOrderParams,
    update: bool,
) -> Result<Value, ActionError> {
    if !supported_macos_manager(&p.manager)
        || p.manager == agent_install::MANAGER
        || p.manager == agent_install::ORBIT_MANAGER
    {
        return Err(unsupported_manager(&p.manager));
    }
    if p.release.is_some() {
        return Err(ActionError::coded(
            "tool.package_invalid",
            "release is for the agent manager",
        ));
    }
    let pin = checked_pin(p)?;
    let _writes = tool_writes();
    let before = host::installed_tool_version(primary_user, &p.manager, &p.package);
    // Already at the pin: nothing to write.
    if pin.is_none() || before.as_deref() != pin {
        permissions.observe_write(primary_user, &p.manager, &p.package, || match pin {
            Some(version) => {
                host::install_tool_version(primary_user, &p.manager, &p.package, version)
            }
            None if update || before.is_some() => {
                host::upgrade_tool(primary_user, &p.manager, &p.package)
            }
            None => host::install_tool(primary_user, &p.manager, &p.package),
        })?;
    }
    let after = host::installed_tool_version(primary_user, &p.manager, &p.package);
    let outcome = write_outcome(&p.package, pin, before.as_deref(), after.as_deref())?;
    let mut out = json!({
        "status": "installed",
        "outcome": outcome,
        "manager": p.manager,
        "package": p.package,
        "installed_version": after,
    });
    if let Some(id) = p.id {
        out["id"] = json!(id);
    }
    Ok(out)
}

/// Removes a Tool. A package Orbit does not own (`package_owned: false`) is only released: the user's software stays.
fn remove_tool(
    permissions: &AppPermissions,
    primary_user: Option<&str>,
    p: &ToolOrderParams,
) -> Result<Value, ActionError> {
    if !supported_macos_manager(&p.manager) {
        return Err(unsupported_manager(&p.manager));
    }
    if is_agent_tool_order(p) {
        return Err(agent_install::core_refusal().into());
    }
    if p.manager == agent_install::ORBIT_MANAGER {
        return Err(unsupported_manager(&p.manager));
    }
    if !p.package_owned {
        return Ok(json!({
            "status": "removed",
            "outcome": "record_only",
            "package_removed": false,
            "manager": p.manager,
            "package": p.package,
        }));
    }
    let _writes = tool_writes();
    permissions.observe_write(primary_user, &p.manager, &p.package, || {
        host::remove_tool(primary_user, &p.manager, &p.package)
    })?;
    Ok(json!({
        "status": "removed",
        "package_removed": true,
        "manager": p.manager,
        "package": p.package,
    }))
}

pub fn macos_tool_managers(primary_user: Option<&str>) -> Value {
    let brew = host::find_program_for_user(primary_user, "brew");
    let entries: [(&str, Option<String>); 11] = [
        ("brew", brew.clone()),
        ("brew-cask", brew),
        ("mas", host::find_program_for_user(primary_user, "mas")),
        (
            "composer",
            host::find_program_for_user(primary_user, "composer"),
        ),
        ("bun", host::find_program_for_user(primary_user, "bun")),
        ("vp", host::find_program_for_user(primary_user, "vp")),
        ("uv", host::find_program_for_user(primary_user, "uv")),
        ("cargo", host::find_program_for_user(primary_user, "cargo")),
        ("pnpm", host::find_program_for_user(primary_user, "pnpm")),
        ("npm", host::find_program_for_user(primary_user, "npm")),
        (agent_install::ORBIT_MANAGER, Some(launchd::RUNTIME.into())),
    ];
    let managers: Vec<Value> = entries
        .into_iter()
        .map(|(manager, scope)| {
            json!({
                "manager": manager,
                "state": if scope.is_some() { "active" } else { "uninstalled" },
                "scope": scope,
                "writes": true,
            })
        })
        .collect();
    json!({ "managers": managers })
}

/// The `remote_control.setup_failed` message with the reason kept: one line of at most
/// [`MAX_SETUP_REASON_CHARS`]. Host setup errors are fixed phrases or OS errors, never tokens.
fn remote_control_setup_failure(error: &std::io::Error) -> String {
    let reason: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_SETUP_REASON_CHARS)
        .collect();
    format!("could not apply host Remote Control settings: {reason}")
}

/// The longest reason a `remote_control.setup_failed` message carries.
const MAX_SETUP_REASON_CHARS: usize = 160;

/// Dispatches one opened JetStream order on macOS. `instance.task_export` and `macos.app_sign` need
/// the node's object channels and are refused here; the order consumer runs them through
/// [`dispatch_order_with`].
#[cfg(test)]
pub fn dispatch_order(ctx: &MacContext, kind: &str, params: &Value) -> ActionResult {
    dispatch_order_with(
        ctx,
        kind,
        params,
        None,
        None,
        None,
        app_sign::RunControls::default(),
    )
}

/// [`dispatch_order`] with the object channels used by `instance.task_export` and `macos.app_sign`.
fn dispatch_order_with(
    ctx: &MacContext,
    kind: &str,
    params: &Value,
    sink: Option<&dyn vmpal::BundleSink>,
    signing_objects: Option<&dyn app_sign::ObjectChannel>,
    credentials: Option<&orbit_ai_forwarder::CredentialClient>,
    signing_controls: app_sign::RunControls,
) -> ActionResult {
    let run_id = Uuid::new_v4();
    match kind {
        action::NODE_CONVERGE => {
            // Before anything on the Mac changes: an order of another Hub does nothing here.
            if let Err(error) = ctx
                .hub_key
                .pin_ordered(params, |key| config::save_hub_key(&ctx.state_dir, key))
            {
                return ActionResult::failure(run_id, error);
            }
            if let Err(error) = ctx
                .hub_origin
                .keep_ordered(params, |url| config::save_hub_url(&ctx.state_dir, url))
            {
                return ActionResult::failure(run_id, error);
            }
            // The Hub's approved provider CLIs: the next state tick activates them ([`super::providers::converge`]).
            if let Some(set) = params.get("provider_clis").filter(|set| !set.is_null()) {
                // A state tick that is activating the held set finishes first. It then neither switches back to a
                // withdrawn release nor records its outcome under this set.
                let lock = ctx.sync.mutation_lock();
                let _guard = lock.blocking_lock();
                let saved =
                    serde_json::from_value::<orbit_proto::provider_cli::ApprovedSet>(set.clone())
                        .map_err(|_| "expected the four known CLIs".to_owned())
                        .and_then(|set| {
                            orbit_agent::provider_cli::save_approved(
                                Path::new(&ctx.state_dir),
                                &set,
                            )
                        });
                if let Err(error) = saved {
                    return ActionResult::failure(
                        run_id,
                        ActionError::coded(
                            "validation.failed",
                            format!("invalid provider_clis: {error}"),
                        ),
                    );
                }
            }
            // An order for the Hub's key, its origin or the provider CLIs alone carries no settings and leaves Remote Control
            // as it is.
            let other_work = params.get("provider_clis").is_some()
                || params[HUB_KEY_PARAM].is_string()
                || params.get(hub_url::PARAM).is_some();
            let applied = if other_work && params.get("settings").is_none() {
                Ok(())
            } else {
                ctx.remote_control
                    .reconcile(&macos_app_install_env(ctx), Some(params))
            };
            match applied {
                Ok(()) => {
                    ActionResult::success(run_id, json!({"state":ctx.fast_baseline_node_state()}))
                }
                Err(error) => {
                    tracing::warn!(%error, "could not apply host Remote Control settings");
                    ActionResult::failure(
                        run_id,
                        ActionError::coded(
                            "remote_control.setup_failed",
                            remote_control_setup_failure(&error),
                        ),
                    )
                }
            }
        }
        action::DEVICES_CONVERGE => {
            let order = serde_json::from_value::<DevicesOrder>(params.clone())
                .ok()
                .filter(|order| order.is_for(&ctx.node));
            let applied = match order {
                None => Err(ActionError::coded(
                    "validation.failed",
                    "invalid devices.converge params",
                )),
                Some(order) => ctx
                    .devices
                    .converge(order)
                    .map_err(|error| device_setup_failure(&error)),
            };
            match applied {
                Ok(()) => {
                    ActionResult::success(run_id, json!({"state": ctx.fast_baseline_node_state()}))
                }
                Err(err) => ActionResult::failure(run_id, err),
            }
        }
        action::PING => ActionResult::success(
            run_id,
            json!({
                "hostname": host::local_hostname(),
                "uptime_secs": host::system_uptime_secs(),
                "agent_uptime_secs": (Utc::now() - ctx.started_at).num_seconds(),
                "platform": "macos",
            }),
        ),
        action::TOOL_MANAGER_LIST => {
            ActionResult::success(run_id, macos_tool_managers(ctx.primary_user.as_deref()))
        }
        action::TOOL_INSTALL => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match tool_write(ctx, &p, false) {
                Ok(out) => ActionResult::success(run_id, out),
                Err(err) => ActionResult::failure(run_id, err),
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_UPDATE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => match tool_write(ctx, &p, true) {
                Ok(out) => ActionResult::success(run_id, out),
                Err(err) => ActionResult::failure(run_id, err),
            },
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_REMOVE => match serde_json::from_value::<ToolOrderParams>(params.clone()) {
            Ok(p) => {
                if !is_agent_tool_order(&p) && ctx.awaiting_fixed_path {
                    ActionResult::failure(
                        run_id,
                        ActionError::coded(
                            "tool.agent_migration_pending",
                            "non-agent macOS tool writes are deferred until orbit-agent runs from /opt/orbit-agent/live/bin/orbit-agent",
                        ),
                    )
                } else {
                    match remove_tool(&ctx.sync.permissions, ctx.primary_user.as_deref(), &p) {
                        Ok(out) => ActionResult::success(run_id, out),
                        Err(err) => ActionResult::failure(run_id, err),
                    }
                }
            }
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded("validation.failed", format!("invalid tool params: {err}")),
            ),
        },
        action::TOOL_CONVERGE => match serde_json::from_value::<ConvergeParams>(params.clone()) {
            Ok(p) => {
                let mut results = Vec::with_capacity(p.tools.len());
                // The agent Tool comes last, so its swap, which starts after the answer, never cuts another Tool's
                // write; a node has one agent Tool.
                let (agents, others): (Vec<_>, Vec<_>) =
                    p.tools.iter().partition(|tool| is_agent_tool_order(tool));
                let ordered = others
                    .into_iter()
                    .map(|tool| (tool, false))
                    .chain(agents.iter().enumerate().map(|(i, tool)| (*tool, i > 0)));
                for (tool, second_agent) in ordered {
                    let outcome = if second_agent {
                        Err(ActionError::coded(
                            "tool.invalid",
                            "a node has one agent Tool; this converge names it twice",
                        ))
                    } else {
                        tool_write(ctx, tool, false)
                    };
                    match outcome {
                        Ok(out) => results.push(out),
                        Err(err) => {
                            let mut failed = json!({
                                "status": "failed",
                                "manager": tool.manager,
                                "package": tool.package,
                                "error_code": err.code(),
                                "error": err.message(),
                            });
                            if let Some(id) = tool.id {
                                failed["id"] = json!(id);
                            }
                            results.push(failed);
                        }
                    }
                }
                let output = converge_receipt(results, || {
                    if ctx.awaiting_fixed_path {
                        return Err("tool.agent_migration_pending");
                    }
                    super::providers::converge(
                        ctx.primary_user.as_deref(),
                        Path::new(&ctx.state_dir),
                    )
                });
                ActionResult::success(run_id, output)
            }
            Err(err) => ActionResult::failure(
                run_id,
                ActionError::coded(
                    "validation.failed",
                    format!("invalid tool.converge params: {err}"),
                ),
            ),
        },
        action::METRICS_EXPORTER_CONVERGE | action::METRICS_EXPORTER_REMOVE => {
            let result = if kind == action::METRICS_EXPORTER_CONVERGE {
                if ctx.awaiting_fixed_path {
                    Err(ActionError::coded(
                        "tool.agent_migration_pending",
                        "metrics exporter converge is deferred until orbit-agent runs from /opt/orbit-agent/live/bin/orbit-agent",
                    ))
                } else {
                    metrics::converge(ctx, params)
                }
            } else {
                metrics::remove(params)
            };
            match result {
                Ok(data) => ActionResult::success(run_id, data),
                Err(err) => ActionResult::failure(run_id, err),
            }
        }
        action::REMOTE_CONTROL_TERMINAL_CONVERGE => {
            match remote_control_terminal::converge(ctx, params) {
                Ok(output) => ActionResult::success(run_id, output),
                Err(err) => ActionResult::failure(run_id, err),
            }
        }
        // Rex and the device tools restart by themselves, so a Mac leaves only once all of them stopped. After a failure
        // this agent stays and supervises them until the Hub asks again. The Terminal goes first: the Hub sees that its
        // order is gone and sends it again to a Mac that stays.
        action::NODE_REMOVE => match remote_control_terminal::retire(ctx).and_then(|()| {
            ctx.devices
                .retire()
                .map_err(|error| device_setup_failure(&error))
        }) {
            Ok(()) => ActionResult::success(
                run_id,
                json!({
                    "launchd": host::is_root(),
                    "label": launchd::unit(),
                    "stopping": true,
                }),
            ),
            Err(error) => ActionResult::failure(run_id, error),
        },
        action::NODE_WIREGUARD_LAN_PEERS => {
            match serde_json::from_value::<orbit_proto::lan_route::WireGuardLanPeers>(
                params.clone(),
            ) {
                Ok(order) => match ctx.wireguard.apply_lan_peers_order(&order) {
                    Ok(output) => {
                        ctx.lan_peers_trigger.notify_one();
                        ActionResult::success(run_id, output)
                    }
                    Err(err) => {
                        // Peer withdrawals may have applied before a failed port rebind; wake the
                        // controller so settle/state publication reflects the live tunnel state.
                        if err.code() != "wireguard.input_invalid" {
                            ctx.lan_peers_trigger.notify_one();
                        }
                        ActionResult::failure(run_id, err)
                    }
                },
                Err(err) => ActionResult::failure(
                    run_id,
                    ActionError::coded(
                        "wireguard.input_invalid",
                        format!("invalid node.wireguard_lan_peers params: {err}"),
                    ),
                ),
            }
        }
        action::INSTANCE_CREATE => {
            let Some(client) = credentials else {
                return ActionResult::failure(
                    run_id,
                    ActionError::from_parts(
                        "no Hub credential client".into(),
                        None,
                        Some("model".into()),
                    ),
                );
            };
            let model = |instance_id, address: Option<&str>| {
                ai_forwarder::admit(client, instance_id, address).map(|env| vmpal::ModelFiles {
                    env,
                    codex_config: ai_forwarder::codex_config(),
                })
            };
            vmpal_result(run_id, ctx, kind, params, |uid, state_dir, params| {
                // A failed startup list must never make the next new VM a legacy clone.
                ai_forwarder::restore(
                    state_dir,
                    &vmpal::SystemHost::new(uid),
                    &config::nats_key_path(&ctx.state_dir),
                    client,
                )
                .map_err(|_| {
                    ActionError::from_parts(
                        "cannot restore model identities".into(),
                        None,
                        Some("model".into()),
                    )
                })?;
                vmpal::create(uid, state_dir, &ctx.routes, &ctx.links, &model, params)
            })
        }
        action::INSTANCE_SLEEP | action::INSTANCE_SLEEP_FROZEN => {
            vmpal_result(run_id, ctx, kind, params, |uid, _, params| {
                vmpal::sleep(uid, &ctx.routes, params)
            })
        }
        action::INSTANCE_WAKE => {
            vmpal_result(run_id, ctx, kind, params, |uid, state_dir, params| {
                vmpal::wake(uid, state_dir, &ctx.routes, params)
            })
        }
        action::INSTANCE_WAKE_TASK => {
            vmpal_result(run_id, ctx, kind, params, |uid, state_dir, params| {
                vmpal::wake_task(uid, state_dir, &ctx.routes, params)
            })
        }
        action::INSTANCE_DESTROY => {
            vmpal_result(run_id, ctx, kind, params, |uid, state_dir, params| {
                vmpal::destroy(uid, state_dir, &ctx.routes, &ctx.links, params)
            })
        }
        action::CONN_SESSION_ISSUE => match conn_session_issue(ctx, params) {
            Ok(output) => ActionResult::success(run_id, output),
            Err(err) => ActionResult::failure(run_id, ActionError::from(err)),
        },
        action::CONN_HOST_SESSION_ISSUE => match conn_host_session_issue(ctx, params) {
            Ok(output) => ActionResult::success(run_id, output),
            Err(err) => {
                ActionResult::failure(run_id, orbit_agent::conn_guest::host::action_error(err))
            }
        },
        action::CONN_SESSION_REVOKE => match vmpal::session_revoke(&conn_guest(ctx), params) {
            Ok(output) => ActionResult::success(run_id, output),
            Err(err) => ActionResult::failure(run_id, ActionError::from(err)),
        },
        action::REMOTE_CONTROL_DROP_PEER => match remote_control_terminal::drop_peer(ctx, params) {
            Ok(output) => ActionResult::success(run_id, output),
            Err(err) => ActionResult::failure(run_id, err),
        },
        action::INSTANCE_TASK_VERIFY => {
            vmpal_result(run_id, ctx, kind, params, |uid, _, params| {
                vmpal::task_verify(uid, params)
            })
        }
        action::INSTANCE_CHECK => vmpal_result(run_id, ctx, kind, params, |uid, _, params| {
            vmpal::check(uid, params)
        }),
        action::INSTANCE_TASK_SYNC => vmpal_result(run_id, ctx, kind, params, vmpal::task_sync),
        action::INSTANCE_TASK_MERGE_BASE => {
            vmpal_result(run_id, ctx, kind, params, |uid, state_dir, params| {
                vmpal::task_merge_base(uid, state_dir, params)
            })
        }
        action::INSTANCE_TASK_EXPORT => match sink {
            Some(sink) => vmpal_result(run_id, ctx, kind, params, |uid, _, params| {
                vmpal::task_export(uid, sink, params)
            }),
            None => ActionResult::failure(
                run_id,
                ActionError::coded(
                    "tasks.bundle_failed",
                    "Could not transfer the reviewed branch from its node.",
                ),
            ),
        },
        action::MACOS_APP_INSTALL => {
            let env = macos_app_install_env(ctx);
            let outcome = match tokio::runtime::Handle::try_current() {
                Ok(handle) => handle.block_on(app_install::run_with_controls(
                    &env,
                    params,
                    &signing_controls,
                )),
                Err(_) => match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt.block_on(app_install::run_with_controls(
                        &env,
                        params,
                        &signing_controls,
                    )),
                    Err(err) => Err(ActionError::coded(
                        orbit_proto::macos_app_install::error_code::STATE_FAILED,
                        format!("failed to initialize async runtime for macos.app_install: {err}"),
                    )),
                },
            };
            match outcome {
                Ok(output) => {
                    if output["app"] == "remote-control"
                        && let Err(err) = ctx.remote_control.reconcile(&env, None)
                    {
                        tracing::warn!(%err, "Remote Control delivered, activation pending");
                    }
                    ActionResult::success(run_id, output)
                }
                Err(err) => ActionResult::failure(run_id, err),
            }
        }
        action::MACOS_APP_SIGN => match signing_objects {
            Some(objects) => match macos_signing_host_state(ctx) {
                Ok(host_state) => {
                    let runner = app_sign::SystemToolRunner {
                        cancel: signing_controls.cancel.clone(),
                    };
                    match app_sign::run_with_controls(
                        &host_state,
                        objects,
                        &runner,
                        params,
                        &signing_controls,
                    ) {
                        Ok(output) => ActionResult::success(run_id, output),
                        Err(err) => ActionResult::failure(run_id, err),
                    }
                }
                Err(err) => ActionResult::failure(run_id, err),
            },
            None => ActionResult::failure(
                run_id,
                ActionError::coded(
                    orbit_proto::macos_signing::error_code::INPUT_UNAVAILABLE,
                    "object channel unavailable for macos.app_sign",
                ),
            ),
        },
        action::CI_SCALESET_RUN => {
            let mut owned = params.clone();
            let order_id = format!("direct.{run_id}");
            ctx.scaleset
                .execute_order_action_with_cancel(&order_id, run_id, &mut owned, None)
        }
        action::MACOS_IOS_DELIVERY => match macos_ios_delivery_host_state(ctx) {
            Ok(host_state) => {
                let runner = app_sign::SystemToolRunner {
                    cancel: signing_controls.cancel.clone(),
                };
                match ios_delivery::run_with_controls(
                    &host_state,
                    Path::new(&ctx.state_dir),
                    signing_objects,
                    &runner,
                    params,
                    &signing_controls,
                ) {
                    Ok(output) => ActionResult::success(run_id, output),
                    Err(err) => ActionResult::failure(run_id, err),
                }
            }
            Err(err) => ActionResult::failure(run_id, err),
        },
        other => ActionResult::failure(run_id, unsupported(other)),
    }
}

/// The refusal of an action that a Mac does not do.
pub(super) fn unsupported(kind: &str) -> ActionError {
    ActionError::coded(
        "node.unsupported_platform",
        format!("action {kind} is not supported on macos"),
    )
}

/// An explicit tool.converge can also confirm the running agent. Leave
/// swaps to the new agent's regular state cycle. Package-only orders
/// never own provider maintenance or report its outcome.
fn converge_receipt(
    results: Vec<Value>,
    providers: impl FnOnce() -> Result<(), &'static str>,
) -> Value {
    let current = results.last().is_some_and(|r| {
        let manager = r["manager"].as_str().unwrap_or_default();
        let package = r["package"].as_str().unwrap_or_default();
        agent_install::is_agent_target(manager, package) && r["status"] == "installed"
    });
    let mut output = json!({"repositories": [], "tools": results});
    if current && let Err(problem) = providers() {
        output["provider_cli_problem"] = json!(problem);
    }
    output
}

/// One Tool write: the agent Tool through the shared agent install, every other manager through the user's package
/// managers.
fn tool_write(ctx: &MacContext, p: &ToolOrderParams, update: bool) -> Result<Value, ActionError> {
    if is_agent_tool_order(p) {
        agent_write(ctx, p)
    } else if p.devices && !ctx.awaiting_fixed_path {
        device_write(ctx, p, update)
    } else if ctx.awaiting_fixed_path {
        Err(ActionError::coded(
            "tool.agent_migration_pending",
            "non-agent macOS tool writes are deferred until orbit-agent runs from /opt/orbit-agent/live/bin/orbit-agent",
        ))
    } else {
        let written = apply_tool_write(
            &ctx.sync.permissions,
            ctx.primary_user.as_deref(),
            p,
            update,
        )?;
        // A caller's own version of a device Tool stays until the Hub orders its pin again.
        if let Err(error) = ctx.devices.follow([p]) {
            tracing::warn!(%error, "could not keep the version of a device tool");
        }
        Ok(written)
    }
}

/// A Tool the Hub writes only for the Mac's Simulators. While the `primary_user` does not own the console it writes
/// nothing and answers `waiting`: the device supervisor installs or updates the Tool after the login.
fn device_write(ctx: &MacContext, p: &ToolOrderParams, update: bool) -> Result<Value, ActionError> {
    // Before the write: the supervisor retries one that fails.
    ctx.devices
        .follow([p])
        .map_err(|error| device_setup_failure(&error))?;
    if let Some(written) = ctx.devices.write(p) {
        return written;
    }
    if update {
        ctx.devices
            .postpone_update(p)
            .map_err(|error| device_setup_failure(&error))?;
    }
    let mut out = json!({
        "status": "waiting",
        "manager": p.manager,
        "package": p.package,
    });
    if let Some(id) = p.id {
        out["id"] = json!(id);
    }
    Ok(out)
}

fn device_setup_failure(error: &std::io::Error) -> ActionError {
    tracing::warn!(%error, "could not set up or stop the device tools");
    ActionError::coded(
        "devices.setup_failed",
        "could not set up or stop the Mac's device tools",
    )
}

/// Builds the host environment for `macos.app_install` from `ctx`.
fn macos_app_install_env(ctx: &MacContext) -> app_install::InstallEnv {
    install_env(&ctx.state_dir, ctx.primary_user.as_deref())
}

pub(super) fn install_env(dir: &str, user: Option<&str>) -> app_install::InstallEnv {
    let resolved_user = user.and_then(|name| host::resolve_unprivileged_user(name).ok());
    let primary_user_ids = resolved_user.as_ref().map(|user| (user.uid, user.gid));
    let user_home = resolved_user
        .map(|user| PathBuf::from(user.home()))
        .or_else(|| {
            (!host::is_root())
                .then(|| std::env::var("HOME").ok())
                .flatten()
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        });
    app_install::InstallEnv::for_host(PathBuf::from(dir), user_home, primary_user_ids)
}

/// Executes `macos.app_install` asynchronously under `MacOrderHandler`.
async fn dispatch_macos_app_install(
    ctx: &MacContext,
    run_id: Uuid,
    params: &Value,
    controls: app_sign::RunControls,
) -> ActionResult {
    let env = macos_app_install_env(ctx);
    match app_install::run_with_controls(&env, params, &controls).await {
        Ok(output) => {
            let supervisor = ctx.remote_control.clone();
            if output["app"] == "remote-control" {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(err) = supervisor.reconcile(&env, None) {
                        tracing::warn!(%err, "Remote Control delivered, activation pending");
                    }
                })
                .await;
            }
            ActionResult::success(run_id, output)
        }
        Err(err) => ActionResult::failure(run_id, err),
    }
}

/// Snapshots and validates this macOS host's identity, actual root effective uid, active console
/// uid, and resolved distinct non-root `primary_user` for `macos.app_sign`.
fn macos_signing_host_state(ctx: &MacContext) -> Result<app_sign::HostState, ActionError> {
    let primary_user = ctx
        .primary_user
        .as_deref()
        .and_then(|name| host::resolve_unprivileged_user(name).ok())
        .map(|user| {
            let home = PathBuf::from(user.home());
            app_sign::SigningUser {
                name: user.name,
                uid: user.uid,
                gid: user.gid,
                home,
            }
        });
    app_sign::HostState::from_live_host(
        ctx.node.clone(),
        Path::new(&ctx.state_dir),
        host::console_uid(),
        primary_user,
    )
}

/// Snapshots and validates physical macOS delivery host identity, root-owned `ios-delivery.toml`,
/// root effective uid, active console uid, and distinct non-root `primary_user` for
/// `macos.ios_delivery`.
fn macos_ios_delivery_host_state(ctx: &MacContext) -> Result<ios_delivery::HostState, ActionError> {
    let primary_user = ctx
        .primary_user
        .as_deref()
        .and_then(|name| host::resolve_unprivileged_user(name).ok())
        .map(|user| {
            let home = PathBuf::from(user.home());
            app_sign::SigningUser {
                name: user.name,
                uid: user.uid,
                gid: user.gid,
                home,
            }
        });
    ios_delivery::HostState::from_live_host(
        ctx.node.clone(),
        Path::new(&ctx.state_dir),
        host::console_uid(),
        primary_user,
    )
}

/// `conn.session_issue`: a session of the clone's Conn Server, sealed to the key the order names.
fn conn_session_issue(ctx: &MacContext, params: &Value) -> Result<Value, String> {
    let p: IssueParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("invalid params: {e}"))?;
    p.check()?;
    let guest = conn_guest(ctx);
    orbit_agent::conn_guest::session_issue(
        &|args, deadline| guest.cli_until(p.instance_id, args, deadline),
        &p,
    )
}

/// `conn.host_session_issue`: a session of the Mac's own Conn Server, the launchd job of the `primary_user` (or a
/// daemon), sealed to the key the order names.
fn conn_host_session_issue(ctx: &MacContext, params: &Value) -> Result<Value, String> {
    let host = orbit_agent::conn_guest::host::LiveHost {
        user: ctx.primary_user.clone(),
    };
    orbit_agent::conn_guest::host::session_issue_action(&host, params)
}

/// Runs a VMPal lifecycle order as the `primary_user` and turns its outcome into the order's result. The clone's AI
/// forwarder registration follows the order: a create admits it before the model files land, a failed create revokes it,
/// and a destroy revokes it before VMPal does anything.
fn vmpal_result(
    run_id: Uuid,
    ctx: &MacContext,
    kind: &str,
    params: &Value,
    run: impl FnOnce(Option<u32>, &Path, &Value) -> Result<Value, ActionError>,
) -> ActionResult {
    let state_dir = Path::new(&ctx.state_dir);
    let outcome = ai_forwarder::run_order(kind, params, || {
        vmpal_run_as(ctx.primary_user.as_deref()).and_then(|uid| run(uid, state_dir, params))
    });
    crate::orders::finalize(run_id, kind, outcome)
}

/// The orders this agent runs now, by id, with each running order's cancellation flag. It outlives
/// one consumer pull, so a redelivery after a pull restart never runs an order a second time while
/// the first run goes on, `operation.cancel` can signal running orders or fence queued ones, and a
/// pending agent swap can fence new orders and drain active ones before restarting the agent.
#[derive(Clone, Default)]
pub struct InFlight(Arc<InFlightInner>);

#[derive(Default)]
struct InFlightInner {
    state: Mutex<InFlightState>,
    idle: Notify,
}

#[derive(Default)]
struct InFlightState {
    orders: HashMap<String, Arc<AtomicBool>>,
    draining: Option<u64>,
    sealed: Option<u64>,
    generation: u64,
}

pub(super) enum CancelClaim {
    Claimed(Claim),
    Signaled,
    Sealed,
}

impl InFlight {
    #[cfg(test)]
    fn claim(&self, order: &str) -> Option<Claim> {
        self.claim_result(order).ok()
    }

    fn claim_result(&self, order: &str) -> Result<Claim, ClaimBusy> {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.draining.is_some() {
            return Err(ClaimBusy::Draining);
        }
        if state.orders.contains_key(order) {
            return Err(ClaimBusy::Running);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        state.orders.insert(order.to_owned(), Arc::clone(&cancel));
        Ok(Claim {
            in_flight: self.clone(),
            order: order.to_owned(),
            cancel,
        })
    }

    /// Acquires a temporary per-order guard for cancellation while draining so queued/idle
    /// scaleset cancellations can still fence the journal safely while blocking a swap restart
    /// mid-journal-write. Once [`Self::drain_and_seal`] has observed zero orders and sealed the
    /// generation for restart, returns [`CancelClaim::Sealed`] so callers retry instead of racing
    /// launchd's restart. If the order is already running, signals its cancellation flag and
    /// returns [`CancelClaim::Signaled`].
    pub(super) fn claim_or_signal(&self, order: &str, signal: bool) -> CancelClaim {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cancel) = state.orders.get(order) {
            if signal {
                cancel.store(true, Ordering::Release);
            }
            return CancelClaim::Signaled;
        }
        if state.sealed.is_some() {
            return CancelClaim::Sealed;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        state.orders.insert(order.to_owned(), Arc::clone(&cancel));
        CancelClaim::Claimed(Claim {
            in_flight: self.clone(),
            order: order.to_owned(),
            cancel,
        })
    }

    /// Takes no more orders for good, and waits up to `limit` for those that run: the agent starts again as its node's
    /// identity.
    pub(super) async fn close(&self, limit: Duration) {
        let guard = self.fence_guard();
        if let Err(orders) = self.drain_and_seal(Some(guard.generation), limit).await {
            tracing::warn!(
                orders,
                "the agent starts again before all of its orders ended"
            );
        }
        // Opened again when dropped.
        std::mem::forget(guard);
    }

    /// Whether no order runs and none waits for a swap.
    pub(super) fn is_idle(&self) -> bool {
        let state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.orders.is_empty() && state.draining.is_none()
    }

    fn fence_guard(&self) -> FenceGuard {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.draining = Some(generation);
        state.sealed = None;
        FenceGuard {
            in_flight: self.clone(),
            generation,
        }
    }

    fn unfence(&self, generation: u64) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.draining == Some(generation) {
            state.draining = None;
        }
        if state.sealed == Some(generation) {
            state.sealed = None;
        }
    }

    /// Waits up to `limit` for every active order to finish and atomically seals `generation` under
    /// the same mutex lock when zero orders remain, preventing late idle-cancel guards from
    /// entering during the flush or launchd swap startup. Returns `Err(count)` when orders are
    /// still running past `limit`.
    async fn drain_and_seal(&self, generation: Option<u64>, limit: Duration) -> Result<(), usize> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let notified = self.0.idle.notified();
            {
                let mut state = self
                    .0
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.orders.is_empty() {
                    state.sealed = generation;
                    return Ok(());
                }
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                let mut state = self
                    .0
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                return if state.orders.is_empty() {
                    state.sealed = generation;
                    Ok(())
                } else {
                    Err(state.orders.len())
                };
            }
        }
    }

    /// What became of the order `id` ([`Journal::outcome`]). No order ends while it looks.
    pub(super) fn outcome(
        &self,
        journal: &Journal,
        id: &str,
    ) -> Result<rpc::OrderOutcomeReply, String> {
        let state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        journal.outcome(id, state.orders.contains_key(id))
    }

    /// Signals an in-flight order or durably fences an unstarted order in the journal so a stale
    /// delivery cannot run later.
    pub(crate) fn cancel(
        &self,
        journal: &Journal,
        call: rpc::CancelOrder,
    ) -> Result<rpc::CancelOrderReply, String> {
        use rpc::CancelOrderReply::{Fenced, Finished, Recovering, Signaled};

        if !orbit_proto::is_order_id(&call.id) {
            return Err("validation.failed: invalid order id".into());
        }
        let state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = journal
            .get(&call.id)
            .map_err(|err| format!("operation.cancel_failed: could not read the journal: {err}"))?;
        if entry.as_ref().is_some_and(|entry| entry.result.is_some()) {
            return Ok(Finished);
        }
        if let Some(cancel) = state.orders.get(&call.id) {
            cancel.store(true, Ordering::Release);
            return Ok(Signaled);
        }
        if entry.is_some() {
            return Ok(Recovering);
        }
        let result = ActionResult::failure(Uuid::nil(), rpc::cancelled());
        journal
            .put(&call.id, &call.kind, &result)
            .map_err(|_| "operation.cancel_failed: could not fence the order".to_owned())?;
        Ok(Fenced)
    }
}

/// An order this agent runs. Dropping it releases the id.
pub(super) struct Claim {
    in_flight: InFlight,
    order: String,
    cancel: Arc<AtomicBool>,
}

impl Claim {
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let empty = {
            let mut state = self
                .in_flight
                .0
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.orders.remove(&self.order);
            state.orders.is_empty()
        };
        if empty {
            self.in_flight.0.idle.notify_waiters();
        }
    }
}

/// Returns true when `kind` mutates installed macOS tools and must serialize with local IPC updates.
fn is_tool_mutation(kind: &str) -> bool {
    matches!(
        kind,
        action::TOOL_INSTALL | action::TOOL_UPDATE | action::TOOL_REMOVE | action::TOOL_CONVERGE
    )
}

/// Receipt and acknowledgement attempts for an order that prepared an agent swap: the swap restarts the agent, so the
/// receipt must be stored first.
const SWAP_RECEIPT_TRIES: usize = 3;

const SWAP_ACK_TRIES: usize = 3;

/// How long a prepared macOS agent swap waits for unrelated active orders (such as a VMPal task
/// check or app signing job) to finish before deferring with `BusyReason::ActiveOrders`. Matches
/// Linux's short order grace so long checks neither get cut off nor fence new orders for 30 s.
const SWAP_ORDER_GRACE: Duration = Duration::from_secs(3);

/// How long a started swap may take to restart this agent before it takes agent writes again. Covers the swap's
/// `launchctl` bound and its health wait.
const SWAP_RESTART_WAIT: Duration = Duration::from_secs(
    swap::COMMAND_LIMIT.as_secs()
        + swap::HEALTH_WAIT.as_secs()
        + swap::HEALTH_WINDOW.as_secs()
        + 30,
);

/// RAII guard for a swap drain fence. Dropping it reopens order admission if this guard's
/// generation is still active, keeping cleanup safe across early returns, receipt failures, and
/// cancelled futures.
struct FenceGuard {
    in_flight: InFlight,
    generation: u64,
}

impl Drop for FenceGuard {
    fn drop(&mut self) {
        self.in_flight.unfence(self.generation);
    }
}

/// An agent swap an order prepared, waiting for the order's receipt. Dropped unstarted (the journal write failed, or
/// the receipt was never stored), it removes its plan file, frees the agent's swap guard, and reopens order admission
/// via its [`FenceGuard`].
pub(crate) struct PendingSwap {
    plan: Option<swap::Plan>,
    node: agent_install::Node,
    fence: Option<FenceGuard>,
}

impl PendingSwap {
    fn take(&mut self) -> Option<swap::Plan> {
        self.plan.take()
    }
}

impl Drop for PendingSwap {
    fn drop(&mut self) {
        if let Some(plan) = self.plan.take() {
            agent_install::abandon(
                &self.node,
                &plan,
                "tool.agent_swap_receipt_unconfirmed",
                "the order's receipt was not stored, so the swap did not start",
            );
        }
        // `self.fence` drops right after the refusal record is persisted, reopening admission.
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MacSwapOutcome {
    Started,
    StartFailed,
    BusyActiveOrders(usize),
    FlushTimedOut,
    FlushFailed,
}

/// Drains unrelated active orders up to `order_grace`, atomically seals admission for restart, then
/// flushes and starts `pending`'s swap. If active orders remain past `order_grace` or the
/// flush times out or errors, persists `tool.agent_update_busy` before dropping the [`FenceGuard`]
/// to reopen order admission so the Hub retries cleanly without cutting off a running Mac
/// check or signing job.
async fn swap_when_drained<E: std::fmt::Display>(
    in_flight: &InFlight,
    changed: &Arc<Notify>,
    mut pending: PendingSwap,
    flush: impl std::future::Future<Output = Result<(), E>>,
    start: impl FnOnce(agent_install::Node, swap::Plan) -> bool + Send + 'static,
    order_grace: Duration,
    restart_wait: Duration,
) -> MacSwapOutcome {
    let fence = pending.fence.take();
    let generation = fence.as_ref().map(|g| g.generation);
    let Some(plan) = pending.take() else {
        drop(fence);
        return MacSwapOutcome::StartFailed;
    };
    let node = pending.node.clone();
    if let Err(active) = in_flight.drain_and_seal(generation, order_grace).await {
        let reason = format!(
            "{active} active order(s) did not finish within {order_grace:?}; deferring agent swap"
        );
        tracing::warn!(active, id = %plan.id, "{reason}");
        let node_for_abandon = node.clone();
        let reason_for_abandon = reason.clone();
        let _ = tokio::task::spawn_blocking(move || {
            agent_install::abandon_busy(
                &node_for_abandon,
                &plan,
                Some(orbit_proto::BusyReason::ActiveOrders),
                &reason_for_abandon,
            );
        })
        .await;
        drop(fence);
        changed.notify_one();
        return MacSwapOutcome::BusyActiveOrders(active);
    }
    match tokio::time::timeout(order_grace, flush).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            let reason = format!("the flush failed ({err}); deferring agent swap");
            tracing::warn!(id = %plan.id, "{reason}");
            let node_for_abandon = node.clone();
            let reason_for_abandon = reason.clone();
            let _ = tokio::task::spawn_blocking(move || {
                agent_install::abandon_busy(&node_for_abandon, &plan, None, &reason_for_abandon);
            })
            .await;
            drop(fence);
            changed.notify_one();
            return MacSwapOutcome::FlushFailed;
        }
        Err(_) => {
            let reason =
                format!("the flush did not end within {order_grace:?}; deferring agent swap");
            tracing::warn!(id = %plan.id, "{reason}");
            let node_for_abandon = node.clone();
            let reason_for_abandon = reason.clone();
            let _ = tokio::task::spawn_blocking(move || {
                agent_install::abandon_busy(&node_for_abandon, &plan, None, &reason_for_abandon);
            })
            .await;
            drop(fence);
            changed.notify_one();
            return MacSwapOutcome::FlushTimedOut;
        }
    }
    let id = plan.id;
    let started = tokio::task::spawn_blocking(move || start(node, plan))
        .await
        .unwrap_or(false);
    if started {
        let changed = Arc::clone(changed);
        tokio::spawn(async move {
            let _fence = fence;
            tokio::time::sleep(restart_wait).await;
            tracing::warn!(%id, "the agent swap did not restart this agent; taking agent writes again");
            agent_install::release_swap(id);
            drop(_fence);
            changed.notify_one();
        });
        MacSwapOutcome::Started
    } else {
        drop(fence);
        changed.notify_one();
        MacSwapOutcome::StartFailed
    }
}

/// What the Hub names to carry the artifact that `artifact`, a part of an order's params, describes. The Hub names the bulk
/// lane only to a Mac that announced it and reported the Hub's own key as its pin, so an order that names nothing keeps
/// its way over NATS. A member that does not read is refused with the rest of the order.
fn carrier_of(artifact: &Value) -> Carrier {
    Carrier::deserialize(&artifact[Carrier::PARAM]).unwrap_or_default()
}

/// Carries out the orders of a Mac, whatever brings them. Clones share the claims on the running orders.
#[derive(Clone)]
pub(super) struct MacOrderHandler {
    /// What an order asks of the Hub goes the way that the order came.
    pub(super) uplink: Uplink,
    /// Names the node's object buckets, also in the Hub's artifact store.
    pub(super) prefix: String,
    pub(super) lane: Arc<Lane>,
    pub(super) ctx: Arc<MacContext>,
    /// Wakes the state report.
    pub(super) changed: Arc<Notify>,
    /// Ends the agent of a node that was removed.
    pub(super) shutdown: Arc<Notify>,
    pub(super) in_flight: InFlight,
}

impl MacOrderHandler {
    /// Where an `instance.task_export` with `params` sends its bundle.
    pub(super) fn bundle_sink(&self, params: &Value) -> Box<dyn vmpal::BundleSink + Send> {
        match carrier_of(params) {
            Carrier::Nats => Box::new(vmpal::JetStreamSink {
                uplink: self.uplink.clone(),
                runtime: tokio::runtime::Handle::current(),
                prefix: self.prefix.clone(),
                node: self.ctx.wire.clone(),
            }),
            Carrier::Bulk => Box::new(vmpal::LaneSink(Arc::clone(&self.lane))),
        }
    }

    /// Has NATS send what waits in the connection. The message bus sends an answer by itself, and the journal answers the order
    /// again when the restart was faster.
    async fn flush(&self) -> Result<(), String> {
        match self.uplink.nats() {
            Some(client) => client.flush().await.map_err(|error| error.to_string()),
            None => Ok(()),
        }
    }

    /// Where an order with `params` reads the input it names and writes its output.
    pub(super) fn signing_objects(
        &self,
        params: &Value,
    ) -> Box<dyn app_sign::ObjectChannel + Send> {
        let (prefix, node) = (self.prefix.clone(), self.ctx.wire.clone());
        match carrier_of(&params["input"]) {
            Carrier::Nats => Box::new(app_sign::JetStreamObjectChannel {
                uplink: self.uplink.clone(),
                runtime: tokio::runtime::Handle::current(),
                prefix,
                node,
            }),
            Carrier::Bulk => Box::new(app_sign::LaneObjectChannel {
                lane: Arc::clone(&self.lane),
                prefix,
                node,
            }),
        }
    }
}

impl OrderHandler for MacOrderHandler {
    type Claim = Claim;
    type After = PendingSwap;

    fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy> {
        self.in_flight.claim_result(order_id)
    }

    fn before_release(&self, after: Option<&mut Self::After>) {
        if let Some(pending) = after {
            pending.fence = Some(self.in_flight.fence_guard());
        }
    }

    async fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        claim: &Self::Claim,
        resuming: bool,
        expires_at: DateTime<Utc>,
        mut request: orbit_proto::ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<Self::After>) {
        // Over the message bus an order holds its claim while it waits for its turn. One that was cancelled there never begins,
        // like one that still waited in JetStream. A scale set order says itself that it left nothing behind.
        if !resuming
            && request.kind != action::CI_SCALESET_RUN
            && claim.cancel.load(Ordering::Acquire)
        {
            return (ActionResult::failure(request.id, rpc::cancelled()), None);
        }
        // Template orders require the sealed delivery id, expiry and
        // inspection journal. Direct tool dispatch cannot authorize a boot.
        if matches!(
            request.kind.as_str(),
            action::PROVIDER_TEMPLATE_INSPECT
                | action::PROVIDER_TEMPLATE_REFRESH
                | action::PROVIDER_TEMPLATE_RECONCILE
        ) {
            let ctx = Arc::clone(&self.ctx);
            let order = claim.order.clone();
            let cancel = claim.cancel_flag();
            return with_progress_ack(delivery, ack_wait, async move {
                let id = request.id;
                // A cancelled inspection ends its running VMPal list. The other orders still need VMPal
                // to clean up after a cancel.
                let stop = (request.kind == action::PROVIDER_TEMPLATE_INSPECT)
                    .then(|| Arc::clone(&cancel));
                let result = tokio::task::spawn_blocking(move || {
                    let uid = match vmpal_run_as(ctx.primary_user.as_deref()) {
                        Ok(uid) => uid,
                        Err(_) => return ActionResult::failure(id, "template owner unavailable"),
                    };
                    let _guard = vmpal::exclusive();
                    vmpal::template::Worker {
                        host: &vmpal::SystemHost::with_cancel(uid, stop),
                        owner: uid.unwrap_or_else(host::effective_uid),
                        state: Path::new(&ctx.state_dir),
                        node: &ctx.node,
                        order: &order,
                        expires_at,
                        cancel: &cancel,
                    }
                    .dispatch(request, resuming)
                })
                .await
                .unwrap_or_else(|_| ActionResult::failure(id, "template worker interrupted"));
                (result, None)
            })
            .await;
        }
        if resuming && request.kind == action::MACOS_APP_SIGN {
            return (
                ActionResult::failure(
                    request.id,
                    ActionError::coded(
                        "operation.interrupted",
                        "macos.app_sign never resumes an interrupted order; send a fresh order with a new output key",
                    ),
                ),
                None,
            );
        }
        if resuming && request.kind == action::CI_SCALESET_RUN {
            orbit_proto::seal::zeroize_value(&mut request.params);
            return (
                ActionResult::failure(
                    request.id,
                    ActionError::coded(
                        "ci.scaleset_interrupted",
                        "the agent stopped while the ci.scaleset_run ran; the one-use JIT configuration cannot be replayed",
                    ),
                ),
                None,
            );
        }
        if resuming && request.kind == action::MACOS_IOS_DELIVERY {
            return (
                ActionResult::failure(
                    request.id,
                    ActionError::coded(
                        "operation.interrupted",
                        "macos.ios_delivery never resumes an interrupted order; inspect state or send a fresh order with a new id",
                    ),
                ),
                None,
            );
        }
        if request.kind == action::MACOS_APP_INSTALL {
            let ctx = Arc::clone(&self.ctx);
            let controls = app_sign::RunControls {
                cancel: Some(claim.cancel_flag()),
                expires_at: Some(expires_at),
            };
            return with_progress_ack(delivery, ack_wait, async move {
                let result =
                    dispatch_macos_app_install(&ctx, request.id, &request.params, controls).await;
                (result, None)
            })
            .await;
        }
        if request.kind == action::CI_SCALESET_RUN {
            let ctx = Arc::clone(&self.ctx);
            let order_id = claim.order.clone();
            let cancel_flag = claim.cancel_flag();
            return with_progress_ack(delivery, ack_wait, async move {
                let action_id = request.id;
                let mut params = request.params;
                tokio::task::spawn_blocking(move || {
                    let result = ctx.scaleset.execute_order_action_with_cancel(
                        &order_id,
                        action_id,
                        &mut params,
                        Some(cancel_flag),
                    );
                    (result, None)
                })
                .await
                .unwrap_or_else(|_| {
                    (
                        ActionResult::failure(
                            action_id,
                            ActionError::coded(
                                "ci.runner_exec_failed",
                                "scaleset order task panicked",
                            ),
                        ),
                        None,
                    )
                })
            })
            .await;
        }
        let ctx = Arc::clone(&self.ctx);
        let sink = self.bundle_sink(&request.params);
        let signing_objects = self.signing_objects(&request.params);
        let credentials = orbit_ai_forwarder::CredentialClient::over(self.uplink.clone());
        let signing_controls = app_sign::RunControls {
            cancel: Some(claim.cancel_flag()),
            expires_at: Some(expires_at),
        };
        with_progress_ack(delivery, ack_wait, async move {
            let mutation_lock = ctx.sync.mutation_lock();
            let _guard = if is_tool_mutation(&request.kind) {
                Some(mutation_lock.lock().await)
            } else {
                None
            };
            let kind = request.kind;
            let params = request.params;
            tokio::task::spawn_blocking(move || {
                let result = dispatch_order_with(
                    &ctx,
                    &kind,
                    &params,
                    Some(&*sink),
                    Some(&*signing_objects),
                    Some(&credentials),
                    signing_controls,
                );
                // The swap an agent Tool write prepared on this thread starts once the receipt is stored.
                let pending = agent_install::take_pending().map(|plan| PendingSwap {
                    plan: Some(plan),
                    node: ctx.agent_node(),
                    fence: None,
                });
                (result, pending)
            })
            .await
            .unwrap_or_else(|_| {
                (
                    ActionResult::failure(Uuid::nil(), "order task panicked"),
                    None,
                )
            })
        })
        .await
    }

    fn receipt_tries(&self, after: Option<&Self::After>) -> usize {
        if after.is_some() {
            SWAP_RECEIPT_TRIES
        } else {
            1
        }
    }

    fn ack_tries(&self, after: Option<&Self::After>) -> usize {
        if after.is_some() { SWAP_ACK_TRIES } else { 1 }
    }

    async fn on_receipt_failed(&self, after: Option<Self::After>) {
        // Dropping the pending swap abandons the plan off the async runtime's worker and then
        // releases its FenceGuard so order admission reopens only after the record is stored.
        if let Some(pending) = after {
            let _ = tokio::task::spawn_blocking(move || drop(pending)).await;
            self.changed.notify_one();
        }
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        fresh: bool,
        acked: bool,
        after: Option<Self::After>,
    ) {
        if let Some(pending) = after {
            if !acked {
                tracing::warn!(
                    id = %order.id,
                    "order not acknowledged; the journal answers it after the restart"
                );
            }
            // The receipt is stored: drain unrelated active orders before restarting this agent, or
            // defer with `BusyReason::ActiveOrders` if a check/signing order is still running.
            let _ = swap_when_drained(
                &self.in_flight,
                &self.changed,
                pending,
                self.flush(),
                |node, plan| agent_install::start(&node, &plan),
                SWAP_ORDER_GRACE,
                SWAP_RESTART_WAIT,
            )
            .await;
            return;
        }
        if fresh {
            if is_tool_mutation(&order.kind) && !self.ctx.awaiting_fixed_path {
                let sync = Arc::clone(&self.ctx.sync);
                let primary_user = self.ctx.primary_user.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    sync.refresh_observed_blocking(
                        primary_user.as_deref(),
                        host::ScanMode::WithOutdated,
                    )
                })
                .await;
            }
            self.changed.notify_one();
        }
        // Also on a journal answer: an earlier delivery may have run `node.remove` and lost its receipt.
        if should_stop_self(&order.kind, result) {
            let _ = self.flush().await;
            cleanup_and_stop(&self.ctx.state_dir);
            self.shutdown.notify_one();
        }
    }
}

/// Leaves the node after `node.remove` answered: stops the Orbit-managed node exporter, Rex and the active
/// WireGuard tunnel, removes the agent's keys, config and journal, and boots out its LaunchDaemon.
fn cleanup_and_stop(state_dir: &str) {
    if host::is_root() {
        if let Err(err) = launchd::ProxyJob::new(Path::new(state_dir)).and_then(|job| job.remove())
        {
            tracing::warn!(%err, "could not remove Orbit Proxy");
        }
        let _ = std::fs::remove_dir_all(Path::new(state_dir).join("proxy"));
    }
    if let Err(err) = metrics::teardown() {
        tracing::warn!(%err, "could not remove the node exporter job");
    }
    if let Err(err) = remote_control_terminal::teardown() {
        tracing::warn!(%err, "could not remove Rex");
    }
    let wg = WireGuardManager::new(state_dir);
    if let Err(err) = wg.disconnect() {
        tracing::warn!(%err, "could not disconnect the active WireGuard tunnel");
    }
    wg.clear_lan_peers_files();
    let _ = std::fs::remove_file(config::nats_key_path(state_dir));
    let _ = std::fs::remove_file(credentials::seal_key_path(state_dir));
    let _ = std::fs::remove_file(config::config_path(state_dir));
    let _ = std::fs::remove_file(config::managed_cache_path(state_dir));
    let _ = std::fs::remove_dir_all(journal_dir(state_dir));
    let _ = std::fs::remove_dir_all(Path::new(state_dir).join("transfers"));
    // The node's certificate for the message bus, with its key.
    let _ = std::fs::remove_dir_all(Path::new(state_dir).join("bus"));
    if host::is_root() {
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("system/{}", launchd::unit())])
            .status();
    }
}

#[cfg(test)]
mod terminal_tests;

#[cfg(test)]
mod tests {
    use orbit_agent::bus::HubOrigin;
    use orbit_agent::lane::HubKey;
    use orbit_proto::seal::SealKey;

    use super::super::context::tests::ctx;
    use super::super::scaleset;
    use super::super::sync::MacSync;
    use super::*;
    use crate::journal::answer;

    #[test]
    fn host_remote_control_drop_requires_durable_storage_only_for_unscoped_orders() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx();
        ctx.remote_control = Arc::new(super::super::host_remote_control::Supervisor::new(
            dir.path(),
            "mac",
            Arc::default(),
        ));
        let drop_order = |params| dispatch_order(&ctx, action::REMOTE_CONTROL_DROP_PEER, &params);
        let peer = "10.44.0.10";
        assert!(drop_order(json!({"peer_ip":peer})).ok);
        // Keep the live supervisor and make atomic publication fail.
        let file = dir.path().join("host-remote-control-refusals.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(file).unwrap();
        assert!(drop_order(json!({"peer_ip":peer,"instance_id":7})).ok);
        let failed = drop_order(json!({"peer_ip":peer}));
        assert!(!failed.ok);
        assert_eq!(
            failed.error_code.as_deref(),
            Some("remote_control.revocation_failed")
        );
    }

    fn params(value: Value) -> ToolOrderParams {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn removal_reports_the_active_launchd_job() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let context = ctx();
        let reply = dispatch_order(&context, action::NODE_REMOVE, &json!({}));
        assert_eq!(reply.output["label"], context.agent_node().unit);
    }

    #[test]
    fn package_ownership_defaults_to_owned_for_older_hubs() {
        let p = params(json!({"manager": "brew", "package": "jq"}));
        assert!(p.package_owned);
        assert_eq!(p.desired_version, None);
        let p = params(
            json!({"manager": "npm", "package": "x", "package_owned": false,
                              "desired_version": "1.2.3"}),
        );
        assert!(!p.package_owned);
        assert_eq!(p.desired_version.as_deref(), Some("1.2.3"));
    }

    /// Relinquishing a package Orbit does not own only releases the Tool; the manager never runs.
    #[test]
    fn removing_an_unowned_tool_keeps_the_users_package() {
        let result = dispatch_order(
            &ctx(),
            action::TOOL_REMOVE,
            &json!({"manager": "brew-cask", "package": "orbit-test-user-app",
                    "package_owned": false}),
        );
        assert!(result.ok, "{result:?}");
        assert_eq!(result.output["outcome"], "record_only");
        assert_eq!(result.output["package_removed"], false);
        assert_eq!(result.output["package"], "orbit-test-user-app");

        let unsupported = dispatch_order(
            &ctx(),
            action::TOOL_REMOVE,
            &json!({"manager": "apt", "package": "jq", "package_owned": false}),
        );
        assert_eq!(
            unsupported.error_code.as_deref(),
            Some("node.unsupported_platform")
        );
    }

    /// A pin is refused before anything runs unless the manager installs exact versions and the pin is exact.
    #[test]
    fn pins_are_checked_before_the_manager_runs() {
        let refused = |value| {
            apply_tool_write(&ctx().sync.permissions, None, &params(value), false)
                .unwrap_err()
                .code()
                .to_owned()
        };
        assert_eq!(
            refused(json!({"manager": "brew", "package": "jq", "desired_version": "1.7"})),
            "validation.failed"
        );
        assert_eq!(
            refused(json!({"manager": "npm", "package": "x", "desired_version": "^1.2"})),
            "validation.failed"
        );
        let pinned = params(json!({"manager": "pnpm", "package": "x", "desired_version": "2.0.1"}));
        assert_eq!(checked_pin(&pinned).unwrap(), Some("2.0.1"));
        let unpinned = params(json!({"manager": "brew", "package": "jq"}));
        assert_eq!(checked_pin(&unpinned).unwrap(), None);
    }

    #[test]
    fn a_pinned_write_must_leave_exactly_the_pin() {
        assert_eq!(
            write_outcome("x", Some("1.2.3"), None, Some("1.2.3")).unwrap(),
            "applied"
        );
        assert_eq!(
            write_outcome("x", Some("1.2.3"), Some("1.2.3"), Some("1.2.3")).unwrap(),
            "unchanged"
        );
        let mismatch = write_outcome("x", Some("1.2.3"), Some("1.0.0"), Some("1.3.0")).unwrap_err();
        assert_eq!(mismatch.code(), "tool.installed_version_mismatch");
        assert_eq!(
            write_outcome("x", Some("1.2.3"), None, None)
                .unwrap_err()
                .code(),
            "tool.installed_version_mismatch"
        );
        assert_eq!(
            write_outcome("x", None, Some("1"), Some("2")).unwrap(),
            "applied"
        );
    }

    /// A resent order is answered from the journal, and the action does not run again.
    #[tokio::test]
    async fn a_resent_order_is_answered_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let key = SealKey::generate();
        let order = Order::sealed(
            "op-1.tool.remove.0".into(),
            action::TOOL_REMOVE.into(),
            "mac",
            &json!({"manager": "brew-cask", "package": "orbit-test-user-app", "package_owned": false}),
            Utc::now() + chrono::TimeDelta::minutes(1),
            &key.public(),
        )
        .unwrap();
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let context = ctx();
        let run = |request: orbit_proto::ActionRequest| {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let result = dispatch_order(&context, &request.kind, &request.params);
            async move { (result, None::<()>) }
        };

        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let first = answer(&journal, "mac", &key, &order, recall, run)
            .await
            .unwrap();
        assert!(first.fresh && first.result.ok);

        let recall = journal.recall(&order.id, &order.kind).unwrap();
        let resent = answer(&journal, "mac", &key, &order, recall, run)
            .await
            .unwrap();
        assert!(!resent.fresh);
        assert_eq!(resent.result, first.result);
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The agent Tool's write holds one process-wide lock; tests that reach it take turns so neither sees the other's
    /// write as a busy install.
    static AGENT_TOOL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn agent_tool_turn() -> std::sync::MutexGuard<'static, ()> {
        AGENT_TOOL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The agent Tool is the core Tool: it cannot be removed, and it is written only by the shared agent install.
    #[test]
    fn the_agent_tool_cannot_be_removed_and_needs_launchd() {
        let _turn = agent_tool_turn();
        let removed = dispatch_order(
            &ctx(),
            action::TOOL_REMOVE,
            &json!({"manager": "agent", "package": "orbit-agent"}),
        );
        assert_eq!(removed.error_code.as_deref(), Some("tool.core"));

        // This test process is no LaunchDaemon: the swap would never be restarted by launchd, so the write refuses
        // before it downloads anything.
        let sha = "a".repeat(64);
        let installed = dispatch_order(
            &ctx(),
            action::TOOL_INSTALL,
            &json!({"manager": "agent", "package": "orbit-agent", "desired_version": "v2",
                    "release": {"url": "https://example.test/orbit-agent.tar.gz", "sha256": sha,
                                "source": "orbit-agent"}}),
        );
        assert_eq!(
            installed.error_code.as_deref(),
            Some("tool.agent_not_under_launchd"),
            "{installed:?}"
        );
        assert!(agent_install::take_pending().is_none());

        // A release pin belongs to the agent manager only.
        let err = apply_tool_write(
            &ctx().sync.permissions,
            None,
            &params(json!({"manager": "brew", "package": "jq", "release": {"url": "https://x"}})),
            false,
        )
        .unwrap_err();
        assert_eq!(err.code(), "tool.package_invalid");
    }

    #[test]
    fn mac_provider_host_keeps_the_ordered_set_without_settings_and_refuses_a_foreign_one() {
        use orbit_agent::provider_cli::load_approved;
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ctx();
        ctx.state_dir = dir.path().display().to_string();
        let mut set = orbit_proto::provider_cli::ApprovedSet::core();
        set.grok.version = "0.0.1".into();
        let order = |set: &orbit_proto::provider_cli::ApprovedSet| {
            let params = json!({"roles": [], "full": false, "provider_clis": set});
            dispatch_order(&ctx, action::NODE_CONVERGE, &params)
        };
        assert!(order(&set).ok);
        assert_eq!(load_approved(dir.path()), Some(set.clone()));
        let mut foreign = set.clone();
        foreign.grok.darwin_arm64.url = "https://downloads.example/agent-host".into();
        assert!(!order(&foreign).ok);
        assert_eq!(load_approved(dir.path()), Some(set));
        // Without the set, missing settings stay an error.
        assert!(!dispatch_order(&ctx, action::NODE_CONVERGE, &json!({"roles": []})).ok);
    }

    /// A Mac nobody configured pins the first Hub key an order brings, tells the Hub, and holds it across a restart. An
    /// order of another Hub changes nothing at all.
    #[test]
    fn a_key_only_converge_pins_the_hub_key_and_another_hub_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        std::fs::write(
            config::config_path(&state_dir),
            br#"{"node":"mac","nats_url":"nats://10.6.0.1:4222"}"#,
        )
        .unwrap();
        // What each start of the daemon does with the stored config.
        let start = || {
            let mut ctx = ctx();
            ctx.state_dir.clone_from(&state_dir);
            ctx.hub_key = config::load(&state_dir).unwrap().pinned_hub_key();
            ctx
        };
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let order = |key: &Value| json!({"roles": [], "full": false, "hub_public_key": key});

        let first = start();
        assert_eq!(first.hub_key.text(), None);
        for bad in [json!("short"), json!(7)] {
            let refused = dispatch_order(&first, action::NODE_CONVERGE, &order(&bad));
            assert_eq!(refused.error_code.as_deref(), Some("hub_key.invalid"));
        }
        assert_eq!(first.hub_key.text(), None);
        let pinned = dispatch_order(&first, action::NODE_CONVERGE, &order(&json!(one)));
        assert!(pinned.ok, "{pinned:?}");
        assert_eq!(first.hub_key.text().as_ref(), Some(&one));

        let approved = orbit_proto::provider_cli::ApprovedSet::core();
        for ctx in [first, start()] {
            assert_eq!(ctx.hub_key.text().as_ref(), Some(&one));
            assert!(dispatch_order(&ctx, action::NODE_CONVERGE, &order(&json!(one))).ok);
            let mut other = order(&json!(two));
            other["provider_clis"] = json!(approved);
            let refused = dispatch_order(&ctx, action::NODE_CONVERGE, &other);
            assert_eq!(refused.error_code.as_deref(), Some("hub_key.mismatch"));
            assert_eq!(orbit_agent::provider_cli::load_approved(dir.path()), None);
        }
        let stored = config::load(&state_dir).unwrap();
        assert_eq!(stored.hub_public_key, Some(one));
        assert_eq!(stored.nats_url.as_deref(), Some("nats://10.6.0.1:4222"));
    }

    const ORIGIN: &str = "https://hub.example.com:8443";

    /// What each start of the daemon does with the config stored in `state_dir`.
    fn started(state_dir: &str) -> MacContext {
        let stored = config::load(state_dir).unwrap();
        let mut ctx = ctx();
        ctx.state_dir = state_dir.to_owned();
        ctx.hub_key = stored.pinned_hub_key();
        ctx.hub_origin = stored.hub_origin();
        ctx
    }

    /// The Hub's origin in the state report of the Mac.
    fn reported_origin(ctx: &MacContext) -> Option<String> {
        let facts = super::super::AgentFacts::default();
        let state = Path::new(&ctx.state_dir);
        facts
            .agent_state(state, ctx.started_at, "seal", &ctx.hub_key, &ctx.hub_origin)
            .hub_url
    }

    fn converge(ctx: &MacContext, more: Value) -> ActionResult {
        let mut params = json!({"roles": [], "full": false});
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        dispatch_order(ctx, action::NODE_CONVERGE, &params)
    }

    /// A Mac enrolled before the origin stores the one an order brings, and only then reports it. Nothing else changes: not
    /// its other settings, not Remote Control. The same origin again writes nothing, and a restart finds it.
    #[test]
    fn a_hub_url_only_converge_stores_the_origin_and_leaves_the_rest() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        let path = config::config_path(&state_dir);
        std::fs::write(
            &path,
            br#"{"node":"mac","nats_url":"nats://10.6.0.1:4222","primary_user":"nick","auto_maintain":false,"ci_scaleset":{"enabled":true}}"#,
        )
        .unwrap();
        let before = config::load(&state_dir).unwrap();
        let first = started(&state_dir);
        first.remote_control.set_opted_in(true);
        first
            .remote_control
            .report(orbit_proto::host_link::StatusFrame::Legacy(
                orbit_proto::state::NodeRemoteControlStatus::Ready,
            ));
        let remote_control =
            |ctx: &MacContext| (ctx.remote_control.snapshot(), ctx.remote_control.digest());
        let screen = remote_control(&first);
        assert_eq!(reported_origin(&first), None);

        let kept = converge(&first, json!({"hub_url": "https://Hub.Example.com:8443/"}));
        assert!(kept.ok, "{kept:?}");
        let with = |url: &str| config::SavedConfig {
            hub_url: Some(url.into()),
            ..before.clone()
        };
        assert_eq!(config::load(&state_dir).unwrap(), with(ORIGIN));
        let file = std::fs::metadata(&path).unwrap();
        assert_eq!(file.mode() & 0o777, 0o600);

        // An atomic write would put another file there.
        let again = converge(&first, json!({"hub_url": ORIGIN}));
        assert!(again.ok, "{again:?}");
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), file.ino());
        assert_eq!(remote_control(&first), screen);
        assert_eq!(reported_origin(&first).as_deref(), Some(ORIGIN));

        // The Hub moved. An order without an origin keeps the last one.
        let next = started(&state_dir);
        assert_eq!(reported_origin(&next).as_deref(), Some(ORIGIN));
        assert!(converge(&next, json!({"hub_url": "https://hub.orbit"})).ok);
        assert!(converge(&next, json!({"hub_public_key": "A".repeat(43)})).ok);
        assert_eq!(reported_origin(&next).as_deref(), Some("https://hub.orbit"));
        let stored = config::load(&state_dir).unwrap();
        assert_eq!(stored.hub_url.as_deref(), Some("https://hub.orbit"));
        assert!(stored.hub_public_key.is_some());

        // Without any of them, missing settings stay an error.
        assert!(!converge(&next, json!({})).ok);
    }

    /// What is no origin and what cannot be stored changes neither the file nor the report, and nothing after it runs. The
    /// Hub key that the same order pinned stays.
    #[test]
    fn a_refused_hub_url_is_never_stored_or_reported_and_keeps_the_new_pin() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        let path = config::config_path(&state_dir);
        std::fs::write(&path, br#"{"node":"mac","auto_maintain":false}"#).unwrap();
        let before = config::load(&state_dir).unwrap();
        let key = "A".repeat(43);
        let approved = orbit_proto::provider_cli::ApprovedSet::core();
        let refused = |ctx: &MacContext, order: Value, code: &str| {
            let held = reported_origin(ctx);
            let refused = converge(ctx, order);
            assert_eq!(refused.error_code.as_deref(), Some(code), "{refused:?}");
            assert!(!format!("{refused:?}").contains("synthetic"));
            assert_eq!(reported_origin(ctx), held);
            assert_eq!(orbit_agent::provider_cli::load_approved(dir.path()), None);
        };

        let ctx = started(&state_dir);
        let bad = "https://synthetic-user:synthetic-secret@hub.orbit";
        for url in [json!(bad), json!("hub.orbit"), json!(""), json!(7)] {
            let order = json!({"hub_url": url, "provider_clis": approved});
            refused(&ctx, order, "hub_url.invalid");
        }
        assert_eq!(config::load(&state_dir).unwrap(), before);

        let order = json!({"hub_public_key": key, "hub_url": bad, "provider_clis": approved});
        refused(&ctx, order, "hub_url.invalid");
        let pinned = config::SavedConfig {
            hub_public_key: Some(key.clone()),
            ..before
        };
        assert_eq!(config::load(&state_dir).unwrap(), pinned);
        assert_eq!(ctx.hub_key.text(), Some(key.clone()));
        assert_eq!(reported_origin(&ctx), None);

        // No file can be written there, first without an origin and then with one.
        let mode = |mode| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for (url, held) in [(ORIGIN, None), ("https://hub.orbit", Some(ORIGIN))] {
            let bytes = std::fs::read(&path).unwrap();
            mode(0o500);
            let order = json!({"hub_public_key": key, "hub_url": url, "provider_clis": approved});
            refused(&ctx, order, "hub_url.save_failed");
            mode(0o700);
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            assert_eq!(reported_origin(&ctx).as_deref(), held);
            assert_eq!(reported_origin(&started(&state_dir)).as_deref(), held);
            assert!(converge(&ctx, json!({"hub_url": url})).ok);
            assert_eq!(reported_origin(&ctx).as_deref(), Some(url));
        }
    }

    /// `ORBIT_HUB_URL` in the daemon's environment is no origin that the Mac keeps: it reports none, so the Hub orders it, and
    /// the order for that very origin stores it. The variable is set in a process of its own.
    #[test]
    fn an_origin_in_the_environment_alone_is_not_reported_until_an_order_stores_it() {
        const CHILD: &str = "ORBIT_TEST_HUB_URL_CHILD";
        let thread = std::thread::current();
        let name = thread.name().expect("libtest test name");
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .env(CHILD, "1")
                .env(hub_url::VAR, ORIGIN)
                .args(["--exact", name])
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        assert_eq!(std::env::var(hub_url::VAR).as_deref(), Ok(ORIGIN));
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        std::fs::write(config::config_path(&state_dir), br#"{"node":"mac"}"#).unwrap();
        for _ in 0..2 {
            let ctx = started(&state_dir);
            assert_eq!(reported_origin(&ctx), None);
        }
        let ctx = started(&state_dir);
        assert!(converge(&ctx, json!({"hub_url": ORIGIN})).ok);
        let stored = config::load(&state_dir).unwrap();
        assert_eq!(stored.hub_url.as_deref(), Some(ORIGIN));
        assert_eq!(reported_origin(&ctx).as_deref(), Some(ORIGIN));
    }

    /// A damaged origin in the config counts as none: the agent starts, reports none, and the next order replaces it.
    #[test]
    fn a_malformed_stored_hub_url_counts_as_none_until_an_order_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        for damaged in ["", "hub.orbit", "https://hub.orbit/path"] {
            let config = json!({"node": "mac", "hub_url": damaged});
            std::fs::write(config::config_path(&state_dir), config.to_string()).unwrap();
            let ctx = started(&state_dir);
            assert_eq!(reported_origin(&ctx), None, "{damaged:?}");
            assert!(converge(&ctx, json!({"hub_url": ORIGIN})).ok);
            assert_eq!(reported_origin(&ctx).as_deref(), Some(ORIGIN));
            let next = started(&state_dir);
            assert_eq!(reported_origin(&next).as_deref(), Some(ORIGIN));
        }
    }

    /// Archives and bundles take the carrier their order names. An order that names none, which is every order until the
    /// Mac reported its pin, goes over NATS and never touches the lane.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_order_moves_its_artifacts_over_the_carrier_it_names() {
        use orbit_bulk::staging::Stored;
        use orbit_proto::instance_publish::{Export, TaskCheckout};
        use orbit_proto::ios_delivery::{IosDeliveryOrder, IosObjectInput, release_id_for_target};
        use orbit_proto::macos_signing::{InputArchive, ObjectKey, Sha256Hex, TargetId};

        let dir = tempfile::tempdir().unwrap();
        let hub = super::super::test_hub::TestHub::serve(dir.path());
        let stored = hub.keep("sign-in-0000001", b"unsigned");
        // No broker listens there: what goes over NATS fails, and fast.
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .request_timeout(Some(Duration::from_millis(100)))
            .connect("nats://127.0.0.1:9")
            .await
            .unwrap();
        let handler = |node: &str, hub_key: Option<[u8; 32]>| {
            let mut ctx = ctx();
            ctx.wire = node.into();
            MacOrderHandler {
                uplink: Uplink::over_nats(client.clone(), "orbit", node),
                prefix: "orbit".into(),
                lane: hub.lane(node, HubKey::new(hub_key), &dir.path().join(node)),
                ctx: Arc::new(ctx),
                changed: Arc::default(),
                shutdown: Arc::default(),
                in_flight: InFlight::default(),
            }
        };
        let sign = |carrier| {
            let input = InputArchive {
                object: ObjectKey::parse("sign-in-0000001").unwrap(),
                sha256: Sha256Hex::parse(&stored.sha256).unwrap(),
                bytes: stored.bytes,
                carrier,
            };
            json!({"input": input})
        };
        let export = |carrier| {
            let commit = || serde_json::from_value(json!("a".repeat(40))).unwrap();
            json!(Export {
                checkout: TaskCheckout {
                    instance_id: 7,
                    branch: "task".into(),
                    commit: commit(),
                },
                object: Uuid::nil(),
                base: commit(),
                carrier,
            })
        };
        let download = async |handler: &MacOrderHandler, carrier, to: &str| {
            let objects = handler.signing_objects(&sign(carrier));
            assert_eq!(
                objects.out_bucket(),
                format!("orbit-out-{}", handler.ctx.wire)
            );
            let (to, expected): (_, Stored) = (dir.path().join(to), stored.clone());
            let read = move || objects.download("sign-in-0000001", &to, &expected);
            tokio::task::spawn_blocking(read).await.unwrap()
        };

        let pinned = handler("mini", Some(hub.key()));
        let error = download(&pinned, Carrier::Nats, "nats.zip")
            .await
            .unwrap_err();
        assert!(error.contains("object relay"), "{error}");
        assert_eq!(hub.asked(), 0);
        for former in [export(Carrier::Nats), json!({}), Value::Null] {
            assert_eq!(carrier_of(&former), Carrier::Nats, "{former}");
        }

        let answer = download(&pinned, Carrier::Bulk, "bulk.zip").await;
        assert_eq!(answer, Ok((stored.bytes, stored.sha256.clone())));
        let path = dir.path().join("bulk.zip");
        assert_eq!(std::fs::read(&path).unwrap(), b"unsigned");
        assert_eq!(pinned.lane.received().names().unwrap(), [""; 0]);
        // An iOS order names its carrier in the same place.
        let ios = |carrier| {
            let target_id = TargetId::parse("acme-ios").unwrap();
            let commit = "a".repeat(40);
            json!(IosDeliveryOrder::Prepare {
                release_id: release_id_for_target(&target_id, &commit).unwrap(),
                target_id,
                device_alias: "primary-phone".into(),
                repository: "acme/mobile-app".into(),
                source_commit: commit,
                ci_run_id: 1,
                ci_run_attempt: 1,
                ci_artifact_id: 1,
                input: IosObjectInput {
                    object_key: ObjectKey::parse("sign-in-0000001").unwrap(),
                    sha256: Sha256Hex::parse(&stored.sha256).unwrap(),
                    bytes: stored.bytes,
                    carrier,
                },
            })
        };
        assert_eq!(carrier_of(&ios(Carrier::Nats)["input"]), Carrier::Nats);
        let objects = pinned.signing_objects(&ios(Carrier::Bulk));
        let (to, expected) = (dir.path().join("ios.zip"), stored.clone());
        let read = move || objects.download("sign-in-0000001", &to, &expected);
        assert_eq!(
            tokio::task::spawn_blocking(read).await.unwrap(),
            Ok((stored.bytes, stored.sha256.clone()))
        );

        let objects = pinned.signing_objects(&sign(Carrier::Bulk));
        let sink = pinned.bundle_sink(&export(Carrier::Bulk));
        let sent = tokio::task::spawn_blocking(move || {
            sink.upload("bundle-1", b"bundle").unwrap();
            // An output past its limit is refused before the Hub hears of it.
            assert!(objects.upload("sign-out-0000002", &path, 7).is_err());
            objects.upload("sign-out-0000001", &path, 8)
        });
        assert_eq!(
            sent.await.unwrap(),
            Ok((stored.bytes, stored.sha256.clone()))
        );
        assert_eq!(hub.kept("sign-out-0000001").unwrap(), b"unsigned");
        assert_eq!(hub.kept("sign-out-0000002"), None);
        assert_eq!(hub.kept("bundle-1").unwrap(), b"bundle");

        // Neither a Mac without a pin nor one that trusts another Hub takes a ticket, and the export says which it was.
        for (node, hub_key, code) in [
            ("nick", None, "bulk.hub_key_missing"),
            ("studio", Some([9; 32]), "bulk.ticket_invalid"),
        ] {
            let handler = handler(node, hub_key);
            let error = download(&handler, Carrier::Bulk, node).await.unwrap_err();
            assert!(error.contains(code), "{error}");
            let sink = handler.bundle_sink(&export(Carrier::Bulk));
            let sent = tokio::task::spawn_blocking(move || sink.upload("bundle-2", b"bundle"));
            assert_eq!(sent.await.unwrap().unwrap_err().code(), code);
        }
        assert_eq!(hub.kept("bundle-2"), None);
    }

    #[test]
    fn mac_provider_host_dispatch_keeps_provider_outcomes_separate_from_tools() {
        for (manager, status) in [
            ("brew", "installed"),
            ("agent", "swapping"),
            ("agent", "failed"),
        ] {
            let item = json!({"manager":manager,"status":status});
            let out = converge_receipt(vec![item.clone()], || panic!("unexpected provider write"));
            assert_eq!(out["tools"], json!([item]));
            assert!(out.get("provider_cli_problem").is_none());
        }
        let agent = json!({"manager":"agent","package":"orbit-agent","status":"installed"});
        let out = converge_receipt(vec![agent.clone()], || Err("conn.host_conn_server_busy"));
        assert_eq!(out["tools"], json!([agent]));
        assert_eq!(out["provider_cli_problem"], "conn.host_conn_server_busy");
    }

    /// The agent Tool comes last in a converge, and a second agent Tool is refused.
    #[test]
    fn converge_runs_the_agent_tool_last_and_once() {
        let _turn = agent_tool_turn();
        let result = dispatch_order(
            &ctx(),
            action::TOOL_CONVERGE,
            &json!({"tools": [
                {"id": 1, "manager": "agent", "package": "orbit-agent", "desired_version": "v2"},
                {"id": 2, "manager": "apt", "package": "jq"},
                {"id": 3, "manager": "agent", "package": "orbit-agent", "desired_version": "v3"},
            ]}),
        );
        assert!(result.ok, "{result:?}");
        let tools = result.output["tools"].as_array().unwrap();
        let ids: Vec<_> = tools.iter().map(|t| t["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [2, 1, 3]);
        assert_eq!(tools[0]["error_code"], "node.unsupported_platform");
        assert_eq!(tools[1]["status"], "failed");
        assert_eq!(tools[2]["error_code"], "tool.invalid");
    }

    #[test]
    fn transient_legacy_path_defers_brew_observation_and_writes() {
        let mut c = ctx();
        c.runtime_version = Some("S1".into());
        c.awaiting_fixed_path = true;

        // NodeState reports the agent Tool version under "orbit" without invoking brew scans.
        let state = c.build_node_state();
        assert!(!state.tools.contains_key(agent_install::MANAGER));
        assert_eq!(
            state
                .tools
                .get(agent_install::ORBIT_MANAGER)
                .and_then(|pkgs| pkgs.get(agent_install::PACKAGE))
                .map(String::as_str),
            Some("S1")
        );
        assert!(!state.tools.contains_key("brew"));
        assert!(!state.tools.contains_key("brew-cask"));

        // Non-agent tool writes and removals are deferred while awaiting fixed-path activation.
        let write_err = tool_write(
            &c,
            &params(json!({"manager": "brew", "package": "jq"})),
            false,
        )
        .unwrap_err();
        assert_eq!(write_err.code(), "tool.agent_migration_pending");

        let remove = dispatch_order(
            &c,
            action::TOOL_REMOVE,
            &json!({"manager": "brew", "package": "jq"}),
        );
        assert!(!remove.ok);
        assert!(
            remove
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("tool.agent_migration_pending:")
        );
    }

    #[test]
    fn transient_legacy_path_defers_metrics_exporter_converge_but_keeps_remove() {
        let mut c = ctx();
        c.runtime_version = Some("S1".into());
        c.awaiting_fixed_path = true;

        let converge = dispatch_order(&c, action::METRICS_EXPORTER_CONVERGE, &json!({}));
        assert!(!converge.ok);
        assert!(
            converge
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("tool.agent_migration_pending:"),
            "unexpected error: {:?}",
            converge.error
        );

        // Removal still reaches `metrics::remove` without hitting the migration deferral guard.
        let remove = dispatch_order(
            &c,
            action::METRICS_EXPORTER_REMOVE,
            &json!({"unexpected": true}),
        );
        assert!(!remove.ok);
        assert!(
            remove
                .error
                .as_deref()
                .unwrap_or_default()
                .starts_with("validation.failed:"),
            "removal should reach metrics::remove validation, got {:?}",
            remove.error
        );
    }

    /// A swap whose receipt was never stored is abandoned: its plan file goes and the record says why.
    #[test]
    fn an_unstarted_swap_is_abandoned_when_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let node = launchd::node(dir.path());
        let plan = swap::Plan {
            id: Uuid::new_v4(),
            root: node.runtime.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: node.unit.clone(),
            state: node.state.clone(),
            target_mode: agent_install::runtime::ActivationMode::FixedLive,
            previous_mode: agent_install::runtime::ActivationMode::FixedLive,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let plan_file = agent_install::plan_path(&node.state, plan.id);
        agent_install::write_json(&plan_file, &plan).unwrap();
        drop(PendingSwap {
            plan: Some(plan.clone()),
            node,
            fence: None,
        });
        assert!(!plan_file.exists());
        let record: orbit_proto::InstallRecord =
            serde_json::from_slice(&std::fs::read(agent_install::record_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(record.id, plan.id);
        assert_eq!(record.outcome, orbit_proto::InstallOutcome::RolledBack);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_swap_receipt_unconfirmed")
        );
    }

    #[test]
    fn an_order_is_claimed_once_until_it_ends() {
        let in_flight = InFlight::default();
        let claim = in_flight.claim("op.0").unwrap();
        assert!(in_flight.claim("op.0").is_none());
        assert!(in_flight.claim("op.1").is_some());
        drop(claim);
        assert!(in_flight.claim("op.0").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn macos_agent_swap_defers_with_active_orders_and_reopens_admission() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let root = dir.path().join("agent");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let id = Uuid::new_v4();
        let plan = swap::Plan {
            id,
            root: root.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: "com.orbit.agent".into(),
            state: state.clone(),
            target_mode: Default::default(),
            previous_mode: Default::default(),
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let node = agent_install::Node {
            runtime: root,
            unit: "com.orbit.agent".into(),
            state: state.clone(),
            swap_unit: "com.orbit.agent.swap".into(),
        };
        let in_flight = InFlight::default();
        let changed = Arc::new(Notify::new());
        // Simulate an active VMPal instance.check order running concurrently with the swap order.
        let active_check = in_flight.claim_result("op.check.1").unwrap();
        let fence = in_flight.fence_guard();
        // While fenced, new order executions receive ClaimBusy::Draining, while scaleset
        // cancellation can still signal active orders and guard idle orders for journal fencing.
        assert!(matches!(
            in_flight.claim_result("op.new.1"),
            Err(ClaimBusy::Draining)
        ));
        assert!(matches!(
            in_flight.claim_or_signal("op.check.1", true),
            CancelClaim::Signaled
        ));
        assert!(active_check.cancel_flag().load(Ordering::Acquire));
        let idle_cancel_guard = match in_flight.claim_or_signal("op.queued.1", true) {
            CancelClaim::Claimed(claim) => claim,
            _ => panic!("expected idle cancel guard while draining"),
        };
        drop(idle_cancel_guard);

        let pending = PendingSwap {
            plan: Some(plan),
            node,
            fence: Some(fence),
        };
        let started = Arc::new(AtomicBool::new(false));
        let started_ref = Arc::clone(&started);
        let outcome = swap_when_drained(
            &in_flight,
            &changed,
            pending,
            async { Ok::<(), &str>(()) },
            move |_, _| {
                started_ref.store(true, Ordering::SeqCst);
                true
            },
            Duration::from_secs(3),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(outcome, MacSwapOutcome::BusyActiveOrders(1));
        assert!(
            !started.load(Ordering::SeqCst),
            "swap must not start while an active order is running"
        );
        // The refusal record names tool.agent_update_busy + BusyReason::ActiveOrders.
        let record: orbit_proto::InstallRecord =
            serde_json::from_slice(&std::fs::read(agent_install::record_path(&state)).unwrap())
                .unwrap();
        assert_eq!(record.id, id);
        assert_eq!(record.outcome, orbit_proto::InstallOutcome::RolledBack);
        assert_eq!(record.error_code.as_deref(), Some("tool.agent_update_busy"));
        assert_eq!(
            record.busy_reason,
            Some(orbit_proto::BusyReason::ActiveOrders)
        );
        // Admission is reopened once the refusal record is saved.
        assert!(in_flight.claim_result("op.new.2").is_ok());
        drop(active_check);
    }

    #[tokio::test(start_paused = true)]
    async fn macos_agent_swap_starts_once_active_orders_finish_within_grace() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let root = dir.path().join("agent");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let plan = swap::Plan {
            id: Uuid::new_v4(),
            root: root.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: "com.orbit.agent".into(),
            state: state.clone(),
            target_mode: Default::default(),
            previous_mode: Default::default(),
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let node = agent_install::Node {
            runtime: root,
            unit: "com.orbit.agent".into(),
            state,
            swap_unit: "com.orbit.agent.swap".into(),
        };
        let in_flight = InFlight::default();
        let changed = Arc::new(Notify::new());
        let active_order = in_flight.claim_result("op.short.1").unwrap();
        let fence = in_flight.fence_guard();
        let release = Arc::new(Notify::new());
        let release_bg = Arc::clone(&release);
        tokio::spawn(async move {
            release_bg.notified().await;
            drop(active_order);
        });
        let pending = PendingSwap {
            plan: Some(plan),
            node,
            fence: Some(fence),
        };
        let started_at = tokio::time::Instant::now();
        let flush_entered = Arc::new(Notify::new());
        let flush_entered_bg = Arc::clone(&flush_entered);
        let flush_gate = Arc::new(Notify::new());
        let flush_gate_bg = Arc::clone(&flush_gate);
        let in_flight_bg = in_flight.clone();
        let changed_bg = Arc::clone(&changed);
        let swap_task = tokio::spawn(async move {
            swap_when_drained(
                &in_flight_bg,
                &changed_bg,
                pending,
                async move {
                    flush_entered_bg.notify_one();
                    flush_gate_bg.notified().await;
                    Ok::<(), &str>(())
                },
                |_, _| true,
                Duration::from_secs(3),
                Duration::from_secs(60),
            )
            .await
        });
        tokio::task::yield_now().await;
        release.notify_one();
        // Wait deterministically until drain_and_seal has completed and entered the flush step.
        flush_entered.notified().await;
        // Once drained and sealed, a late idle scaleset cancel cannot sneak in during flush.
        assert!(matches!(
            in_flight.claim_or_signal("op.late_cancel", true),
            CancelClaim::Sealed
        ));
        flush_gate.notify_one();
        let outcome = swap_task.await.unwrap();
        assert_eq!(outcome, MacSwapOutcome::Started);
        assert!(
            started_at.elapsed() < Duration::from_secs(3),
            "drain should wake immediately rather than waiting out the grace deadline"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn macos_agent_swap_defers_on_flush_timeout_and_drops_fence_on_unstarted_drop() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let root = dir.path().join("agent");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let mk_plan = |id| swap::Plan {
            id,
            root: root.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: "com.orbit.agent".into(),
            state: state.clone(),
            target_mode: Default::default(),
            previous_mode: Default::default(),
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let mk_node = || agent_install::Node {
            runtime: root.clone(),
            unit: "com.orbit.agent".into(),
            state: state.clone(),
            swap_unit: "com.orbit.agent.swap".into(),
        };

        let in_flight = InFlight::default();
        let changed = Arc::new(Notify::new());

        // Dropping an unstarted PendingSwap reopens admission automatically via FenceGuard.
        let fence = in_flight.fence_guard();
        assert!(matches!(
            in_flight.claim_result("op.fenced"),
            Err(ClaimBusy::Draining)
        ));
        drop(PendingSwap {
            plan: Some(mk_plan(Uuid::new_v4())),
            node: mk_node(),
            fence: Some(fence),
        });
        assert!(in_flight.claim_result("op.after_drop").is_ok());

        // A stalled NATS flush defers the swap with tool.agent_update_busy and reopens admission.
        let flush_id = Uuid::new_v4();
        let fence = in_flight.fence_guard();
        let started = Arc::new(AtomicBool::new(false));
        let started_ref = Arc::clone(&started);
        let outcome = swap_when_drained(
            &in_flight,
            &changed,
            PendingSwap {
                plan: Some(mk_plan(flush_id)),
                node: mk_node(),
                fence: Some(fence),
            },
            std::future::pending::<Result<(), &str>>(),
            move |_, _| {
                started_ref.store(true, Ordering::SeqCst);
                true
            },
            Duration::from_secs(3),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(outcome, MacSwapOutcome::FlushTimedOut);
        assert!(!started.load(Ordering::SeqCst));
        let record: orbit_proto::InstallRecord =
            serde_json::from_slice(&std::fs::read(agent_install::record_path(&state)).unwrap())
                .unwrap();
        assert_eq!(record.id, flush_id);
        assert_eq!(record.error_code.as_deref(), Some("tool.agent_update_busy"));
        assert!(in_flight.claim_result("op.after_flush_timeout").is_ok());

        // An immediate NATS flush error also defers with tool.agent_update_busy and reopens admission.
        let err_id = Uuid::new_v4();
        let fence = in_flight.fence_guard();
        let err_outcome = swap_when_drained(
            &in_flight,
            &changed,
            PendingSwap {
                plan: Some(mk_plan(err_id)),
                node: mk_node(),
                fence: Some(fence),
            },
            async { Err::<(), &str>("transport disconnected") },
            |_, _| panic!("swap must not start after flush failure"),
            Duration::from_secs(3),
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(err_outcome, MacSwapOutcome::FlushFailed);
        let err_record: orbit_proto::InstallRecord =
            serde_json::from_slice(&std::fs::read(agent_install::record_path(&state)).unwrap())
                .unwrap();
        assert_eq!(err_record.id, err_id);
        assert_eq!(
            err_record.error_code.as_deref(),
            Some("tool.agent_update_busy")
        );
        assert!(in_flight.claim_result("op.after_flush_err").is_ok());
    }

    #[test]
    fn host_remote_control_setup_failure_keeps_a_sanitized_reason() {
        // An on order without the host identity fails while parsing, before any host setup.
        let result = dispatch_order(
            &ctx(),
            action::NODE_CONVERGE,
            &json!({"settings": {"remote_control": true}}),
        );
        assert!(!result.ok);
        assert_eq!(
            result.error_code.as_deref(),
            Some("remote_control.setup_failed")
        );
        let error = result.error.unwrap_or_default();
        let reason = error
            .split_once("could not apply host Remote Control settings: ")
            .map(|(_, reason)| reason)
            .unwrap_or_default();
        assert!(!reason.is_empty(), "the cause is kept: {error}");

        let long = std::io::Error::other(format!("line one\nline two {}", "x".repeat(400)));
        let message = remote_control_setup_failure(&long);
        assert!(!message.contains('\n'), "{message}");
        assert!(
            message.starts_with("could not apply host Remote Control settings: line one line two")
        );
        assert_eq!(
            message.chars().count(),
            "could not apply host Remote Control settings: ".len() + MAX_SETUP_REASON_CHARS
        );
    }

    #[test]
    fn macos_app_sign_refuses_without_object_channel() {
        let result = dispatch_order(&ctx(), action::MACOS_APP_SIGN, &json!({}));
        assert!(!result.ok);
        assert_eq!(
            result.error_code.as_deref(),
            Some(orbit_proto::macos_signing::error_code::INPUT_UNAVAILABLE)
        );
    }

    #[test]
    fn macos_app_install_dispatches_and_validates_order_params() {
        let result = dispatch_order(&ctx(), action::MACOS_APP_INSTALL, &json!({}));
        assert!(!result.ok);
        assert_eq!(
            result.error_code.as_deref(),
            Some(orbit_proto::macos_app_install::error_code::VALIDATION_FAILED)
        );
    }

    #[test]
    fn macos_app_sign_refuses_non_root_agent_at_host_state_construction_before_storage() {
        if host::is_root() {
            return;
        }
        struct PanicObjects;
        impl app_sign::ObjectChannel for PanicObjects {
            fn out_bucket(&self) -> String {
                panic!("object storage must not be touched when host state is refused");
            }
            fn download(
                &self,
                _: &str,
                _: &std::path::Path,
                _: &orbit_bulk::staging::Stored,
            ) -> Result<(u64, String), String> {
                panic!("object download must not run when host state is refused");
            }
            fn upload(
                &self,
                _: &str,
                _: &std::path::Path,
                _: u64,
            ) -> Result<(u64, String), String> {
                panic!("object upload must not run when host state is refused");
            }
        }
        let mut signer_ctx = ctx();
        signer_ctx.node = "signer-mac".into();
        // Without apple-signing.toml present in state_dir, host state fails closed with HOST_REFUSED.
        let err = macos_signing_host_state(&signer_ctx)
            .expect_err("agent without apple-signing.toml must fail host state construction");
        assert_eq!(
            err.code(),
            orbit_proto::macos_signing::error_code::HOST_REFUSED
        );
        let result = dispatch_order_with(
            &signer_ctx,
            action::MACOS_APP_SIGN,
            &json!({}),
            None,
            Some(&PanicObjects),
            None,
            app_sign::RunControls::default(),
        );
        assert!(!result.ok);
        assert_eq!(
            result.error_code.as_deref(),
            Some(orbit_proto::macos_signing::error_code::HOST_REFUSED)
        );
    }

    #[test]
    fn in_flight_cancel_fences_queued_signals_running_and_reports_finished() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let in_flight = InFlight::default();
        let cancel = |id: &str| rpc::CancelOrder {
            id: id.into(),
            kind: action::MACOS_APP_SIGN.into(),
        };

        assert_eq!(
            in_flight.cancel(&journal, cancel("op.sign.0")).unwrap(),
            rpc::CancelOrderReply::Fenced
        );
        let crate::journal::Recall::Answer(fenced) =
            journal.recall("op.sign.0", action::MACOS_APP_SIGN).unwrap()
        else {
            panic!("fenced order must answer from journal");
        };
        assert_eq!(fenced.error_code.as_deref(), Some("operation.cancelled"));
        assert_eq!(
            in_flight.cancel(&journal, cancel("op.sign.0")).unwrap(),
            rpc::CancelOrderReply::Finished
        );

        let claim = in_flight.claim("op.sign.1").unwrap();
        assert!(!claim.cancel_flag().load(Ordering::Acquire));
        assert_eq!(
            in_flight.cancel(&journal, cancel("op.sign.1")).unwrap(),
            rpc::CancelOrderReply::Signaled
        );
        assert!(claim.cancel_flag().load(Ordering::Acquire));
        drop(claim);

        journal.start("op.sign.2", action::MACOS_APP_SIGN).unwrap();
        assert_eq!(
            in_flight.cancel(&journal, cancel("op.sign.2")).unwrap(),
            rpc::CancelOrderReply::Recovering
        );
    }

    #[test]
    fn dispatches_wireguard_lan_peers_order_and_rejects_invalid_input() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().display().to_string();
        let sync = Arc::new(MacSync::new(&state_dir));
        let scaleset = Arc::new(scaleset::NativeRunner::new(
            dir.path(),
            scaleset::NativeRunnerConfig::default(),
        ));
        let wireguard = WireGuardManager::new(&state_dir);
        let lan_peers_trigger = wireguard.tunnel_up_notify();
        let ctx = MacContext {
            node: "nick".into(),
            wire: "nick".into(),
            state_dir,
            hub_key: HubKey::default(),
            hub_origin: HubOrigin::default(),
            primary_user: None,
            started_at: Utc::now(),
            sync,
            runtime_version: None,
            awaiting_fixed_path: false,
            remote_control: Default::default(),
            terminal: remote_control_terminal::tests::unused(),
            devices: crate::macos::devices::Supervisor::unused(),
            routes: Arc::new(vmpal::Routes::new(Box::new(|_| Err("no routes".into())))),
            links: Arc::new(vmpal::Links::unused()),
            scaleset,
            wireguard,
            lan_peers_trigger,
            lan_addresses: Box::new(Vec::new),
            scans: crate::macos::context::HostScans::live(),
        };

        let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [10u8; 32]);
        let res = dispatch_order(
            &ctx,
            action::NODE_WIREGUARD_LAN_PEERS,
            &json!({
                "listen_port": 51820,
                "lan_peers": [{
                    "name": "beast",
                    "public_key": key,
                    "endpoint": "192.168.6.20:51820",
                    "allowed_ips": "10.44.0.10/32"
                }]
            }),
        );
        assert!(res.ok, "{res:?}");
        assert_eq!(res.output["listen_port"], 51820);
        assert_eq!(res.output["lan_peers"], 1);
        assert_eq!(res.output["applied"], false);
        assert_eq!(ctx.wireguard.load_lan_peers().lan_peers.len(), 1);

        // Empty order clears persisted LAN peers.
        let cleared = dispatch_order(
            &ctx,
            action::NODE_WIREGUARD_LAN_PEERS,
            &json!({"lan_peers": []}),
        );
        assert!(cleared.ok, "{cleared:?}");
        assert!(ctx.wireguard.load_lan_peers().lan_peers.is_empty());

        // Invalid listen_port 0 is rejected with `wireguard.input_invalid`.
        let bad = dispatch_order(
            &ctx,
            action::NODE_WIREGUARD_LAN_PEERS,
            &json!({"listen_port": 0, "lan_peers": []}),
        );
        assert!(!bad.ok);
        assert_eq!(bad.error_code.as_deref(), Some("wireguard.input_invalid"));
    }

    #[test]
    fn macos_reports_orbit_agent_solely_under_orbit_manager_and_handles_orbit_tools() {
        let _turn = agent_tool_turn();

        let mut c = ctx();
        c.runtime_version = Some("v42".into());
        c.awaiting_fixed_path = true;

        // Both full NodeState and fast_baseline_node_state report orbit-agent solely under "orbit".
        for state in [c.build_node_state(), c.fast_baseline_node_state()] {
            assert!(!state.tools.contains_key(agent_install::MANAGER));
            assert_eq!(
                state
                    .tools
                    .get(agent_install::ORBIT_MANAGER)
                    .and_then(|pkgs| pkgs.get(agent_install::PACKAGE))
                    .map(String::as_str),
                Some("v42")
            );
        }

        // `tool.manager_list` advertises "orbit" and omits legacy "agent".
        let listed = macos_tool_managers(None);
        let listed_names: Vec<&str> = listed["managers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["manager"].as_str())
            .collect();
        assert!(listed_names.contains(&agent_install::ORBIT_MANAGER));
        assert!(!listed_names.contains(&agent_install::MANAGER));

        // `tool.remove` refuses `("orbit", "orbit-agent")` as core even while awaiting fixed path,
        // and defers `("orbit", "acme")` while awaiting fixed path.
        let removed_core = dispatch_order(
            &c,
            action::TOOL_REMOVE,
            &json!({"manager": "orbit", "package": "orbit-agent"}),
        );
        assert_eq!(removed_core.error_code.as_deref(), Some("tool.core"));

        let removed_other_deferred = dispatch_order(
            &c,
            action::TOOL_REMOVE,
            &json!({"manager": "orbit", "package": "acme"}),
        );
        assert_eq!(
            removed_other_deferred.error_code.as_deref(),
            Some("tool.agent_migration_pending")
        );

        // Once on fixed path, `("orbit", "acme")` is rejected as unsupported on install/update/remove,
        // while `("orbit", "orbit-agent")` routes to `agent_install::write`.
        c.awaiting_fixed_path = false;
        let removed_other = dispatch_order(
            &c,
            action::TOOL_REMOVE,
            &json!({"manager": "orbit", "package": "acme", "package_owned": false}),
        );
        assert_eq!(
            removed_other.error_code.as_deref(),
            Some("node.unsupported_platform")
        );

        let installed_other = dispatch_order(
            &c,
            action::TOOL_INSTALL,
            &json!({"manager": "orbit", "package": "acme"}),
        );
        assert_eq!(
            installed_other.error_code.as_deref(),
            Some("node.unsupported_platform")
        );

        let sha = "a".repeat(64);
        let installed_orbit_agent = dispatch_order(
            &c,
            action::TOOL_INSTALL,
            &json!({
                "manager": "orbit",
                "package": "orbit-agent",
                "desired_version": "v43",
                "release": {
                    "url": "https://example.test/orbit-agent.tar.gz",
                    "sha256": sha,
                    "source": "orbit-agent",
                },
            }),
        );
        assert_eq!(
            installed_orbit_agent.error_code.as_deref(),
            Some("tool.agent_not_under_launchd"),
            "{installed_orbit_agent:?}"
        );
        assert!(agent_install::take_pending().is_none());

        // `tool.converge` partitions `("orbit", "orbit-agent")` with `("agent", "orbit-agent")`
        // last and refuses a duplicate agent Tool across the two manager spellings.
        let converge = dispatch_order(
            &c,
            action::TOOL_CONVERGE,
            &json!({"tools": [
                {"id": 1, "manager": "orbit", "package": "orbit-agent", "desired_version": "v43"},
                {"id": 2, "manager": "orbit", "package": "acme"},
                {"id": 3, "manager": "agent", "package": "orbit-agent", "desired_version": "v44"},
            ]}),
        );
        assert!(converge.ok, "{converge:?}");
        let tools = converge.output["tools"].as_array().unwrap();
        let ids: Vec<_> = tools.iter().map(|t| t["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, [2, 1, 3]);
        assert_eq!(tools[0]["error_code"], "node.unsupported_platform");
        assert_eq!(tools[1]["manager"], "orbit");
        assert_eq!(tools[1]["status"], "failed");
        assert_eq!(tools[2]["error_code"], "tool.invalid");

        // `converge_receipt` triggers provider convergence for `("orbit", "orbit-agent")` installed,
        // and does not trigger for `("orbit", "acme")` or swapping status.
        for item in [
            json!({"manager": "orbit", "package": "acme", "status": "installed"}),
            json!({"manager": "orbit", "package": "orbit-agent", "status": "swapping"}),
        ] {
            let out = converge_receipt(vec![item], || panic!("unexpected provider write"));
            assert!(out.get("provider_cli_problem").is_none());
        }
        let orbit_installed =
            json!({"manager": "orbit", "package": "orbit-agent", "status": "installed"});
        let out = converge_receipt(vec![orbit_installed.clone()], || {
            Err("conn.host_conn_server_busy")
        });
        assert_eq!(out["tools"], json!([orbit_installed]));
        assert_eq!(out["provider_cli_problem"], "conn.host_conn_server_busy");
    }
}
