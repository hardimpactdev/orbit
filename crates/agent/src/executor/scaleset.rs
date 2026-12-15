//! Thin `executor::dispatch` adapter for `action::CI_SCALESET_RUN`.
//!
//! All Incus provisioning, security verification, private stdin JIT handoff, and identity-checked
//! cleanup live in [`orbit_agent::scaleset_runner`] so integration tests exercise the exact
//! production implementation.

use orbit_agent::scaleset_runner::{self, IncusTarget};
use orbit_proto::ActionError;
use orbit_proto::scaleset::RunRequest;
use serde_json::Value;

use super::roles::{access, instances, runtime::Flavor};
use super::{Context, cancellation};

fn resolve_target(ctx: &Context) -> Result<IncusTarget, ActionError> {
    let settings = ctx.roles.effective();
    let bridge = instances::bridge(&settings);
    let bridge_gateway = access::bridge_gateway(&settings)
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
        project: instances::project(&settings, Flavor::Development),
        pool: instances::pool(&settings, Flavor::Development),
        bridge,
        bridge_gateway,
        isolated: true,
    })
}

/// Entrypoint for `executor::dispatch` (`action::CI_SCALESET_RUN`).
pub(super) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let request: RunRequest = serde_json::from_value(params.clone()).map_err(|err| {
        ActionError::coded(
            "ci.scaleset_input_invalid",
            format!("invalid ci.scaleset_run parameters: {err}"),
        )
    })?;
    request
        .validate()
        .map_err(|msg| ActionError::coded("ci.scaleset_input_invalid", msg))?;
    let target = resolve_target(ctx)?;
    let cancel = cancellation::signal().unwrap_or_default();
    let result = scaleset_runner::execute(&target, &request, &cancel)?;
    serde_json::to_value(result).map_err(|err| ActionError::from(err.to_string()))
}
