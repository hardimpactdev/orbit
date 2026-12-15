//! Thin `executor::dispatch` adapter for `action::CI_SCALESET_RUN`.
//!
//! All Incus provisioning, security verification, durable intent tracking, private stdin JIT
//! handoff, and identity-checked cleanup live in [`orbit_agent::scaleset_runner`] so integration
//! tests exercise the exact production implementation.

use std::path::PathBuf;

use orbit_agent::scaleset_runner::{self, IncusTarget};
use orbit_proto::ActionError;
use orbit_proto::scaleset::RunRequest;
use serde::Deserialize as _;
use serde_json::Value;

use super::roles::{self, access, instances, runtime::Flavor};
use super::{Context, cancellation};

fn state_dir(settings: &roles::Settings) -> PathBuf {
    PathBuf::from(&settings.state).join("ci-scaleset")
}

fn resolve_target_from_settings(settings: &roles::Settings) -> Result<IncusTarget, ActionError> {
    let bridge = instances::bridge(settings);
    let bridge_gateway = access::bridge_gateway(settings)
        .map_err(|err| ActionError::coded("ci.incus_unavailable", err))?
        .ok_or_else(|| {
            ActionError::coded(
                "ci.incus_unavailable",
                format!("Incus bridge {bridge} has no IPv4 gateway address"),
            )
        })?;
    Ok(IncusTarget {
        socket: None,
        prefix: settings.prefix.clone(),
        project: instances::project(settings, Flavor::Development),
        pool: instances::pool(settings, Flavor::Development),
        bridge,
        bridge_gateway,
        isolated: true,
        state_dir: state_dir(settings),
    })
}

fn resolve_target(ctx: &Context) -> Result<IncusTarget, ActionError> {
    let settings = ctx.roles.effective();
    resolve_target_from_settings(&settings)
}

/// Reconciles any interrupted owned CI runner containers recorded in `<state>/ci-scaleset` before
/// the Technician begins pulling new orders. Never performs a broad Incus sweep.
pub(crate) fn reconcile_on_startup(roles: &roles::Settings) {
    let settings = roles.effective();
    let dir = state_dir(&settings);
    if !dir.exists() {
        return;
    }
    let target = match resolve_target_from_settings(&settings) {
        Ok(target) => target,
        Err(_) => IncusTarget {
            socket: None,
            prefix: settings.prefix.clone(),
            project: instances::project(&settings, Flavor::Development),
            pool: instances::pool(&settings, Flavor::Development),
            bridge: instances::bridge(&settings),
            bridge_gateway: std::net::Ipv4Addr::new(10, 253, 0, 1),
            isolated: true,
            state_dir: dir,
        },
    };
    let report = scaleset_runner::reconcile_interrupted(&target);
    if report.cleaned > 0 || report.quarantined > 0 {
        tracing::info!(
            cleaned = report.cleaned,
            quarantined = report.quarantined,
            "completed Technician startup reconciliation for CI Scale Set state"
        );
    }
}

/// Entrypoint for `executor::dispatch` (`action::CI_SCALESET_RUN`). Deserializes directly from
/// `&Value` without cloning the JSON tree.
pub(super) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let request = RunRequest::deserialize(params).map_err(|err| {
        ActionError::coded(
            "ci.scaleset_input_invalid",
            format!("invalid ci.scaleset_run parameters: {err}"),
        )
    })?;
    run_request(ctx, request)
}

/// Entrypoint for owned order execution: deserializes [`RunRequest`] and immediately zeroizes
/// `params` before executing the disposable CI container so no unzeroized JSON copy of
/// `jit_config` lingers in heap memory during the job run.
pub(super) fn run_owned(ctx: &Context, params: &mut Value) -> Result<Value, ActionError> {
    let parsed = RunRequest::deserialize(&*params);
    orbit_proto::seal::zeroize_value(params);
    *params = Value::Null;
    let request = parsed.map_err(|err| {
        ActionError::coded(
            "ci.scaleset_input_invalid",
            format!("invalid ci.scaleset_run parameters: {err}"),
        )
    })?;
    run_request(ctx, request)
}

fn run_request(ctx: &Context, request: RunRequest) -> Result<Value, ActionError> {
    request
        .validate()
        .map_err(|msg| ActionError::coded("ci.scaleset_input_invalid", msg))?;
    let target = resolve_target(ctx)?;
    let cancel = cancellation::signal().unwrap_or_default();
    let result = scaleset_runner::execute(&target, &request, &cancel)?;
    serde_json::to_value(result).map_err(|err| ActionError::from(err.to_string()))
}
