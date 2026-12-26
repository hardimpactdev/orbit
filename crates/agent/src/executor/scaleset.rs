//! Thin `executor::dispatch` adapter for `action::CI_SCALESET_RUN`.
//!
//! All Incus provisioning, security verification, durable intent tracking, private stdin JIT
//! handoff, and identity-checked cleanup live in [`orbit_agent::scaleset_runner`] so integration
//! tests exercise the exact production implementation.

use std::path::PathBuf;

use orbit_agent::scaleset_runner::{self, IncusTarget, RunFailure};
use orbit_proto::scaleset::{RunAssignment, RunRequest, TARGET_MISMATCH_CODE};
use orbit_proto::{ActionError, ActionResult};
use serde::Deserialize as _;
use serde_json::Value;
use uuid::Uuid;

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
/// the Orbit Agent begins pulling new orders. Never performs a broad Incus sweep.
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
            "completed Orbit Agent startup reconciliation for CI Scale Set state"
        );
    }
}

/// Entrypoint for `executor::dispatch` (`action::CI_SCALESET_RUN`). Deserializes directly from
/// `&Value` without cloning the JSON tree and returns a complete [`ActionResult`] preserving
/// explicit assignment-bound [`orbit_proto::scaleset::CleanupEvidence`] on verified-clean failures.
pub(super) fn run_action(ctx: &Context, id: Uuid, params: &Value) -> ActionResult {
    let assignment = match RunAssignment::deserialize(params) {
        Ok(assignment) => assignment,
        Err(err) => {
            return scaleset_runner::to_action_result(
                id,
                Err(RunFailure::unverified(ActionError::coded(
                    "ci.scaleset_input_invalid",
                    format!("invalid ci.scaleset_run parameters: {err}"),
                ))),
            );
        }
    };
    run_assignment(ctx, id, assignment)
}

/// Entrypoint for owned order execution: deserializes [`RunAssignment`] and immediately zeroizes
/// `params` before executing the disposable CI container so no unzeroized JSON copy of
/// `jit_config` lingers in heap memory during the job run.
pub(super) fn run_owned_action(ctx: &Context, id: Uuid, params: &mut Value) -> ActionResult {
    let parsed = RunAssignment::deserialize(&*params);
    orbit_proto::seal::zeroize_value(params);
    *params = Value::Null;
    let assignment = match parsed {
        Ok(assignment) => assignment,
        Err(err) => {
            return scaleset_runner::to_action_result(
                id,
                Err(RunFailure::unverified(ActionError::coded(
                    "ci.scaleset_input_invalid",
                    format!("invalid ci.scaleset_run parameters: {err}"),
                ))),
            );
        }
    };
    run_assignment(ctx, id, assignment)
}

fn run_assignment(ctx: &Context, id: Uuid, assignment: RunAssignment) -> ActionResult {
    match assignment {
        RunAssignment::LinuxIncus(request) => run_request(ctx, id, request),
        RunAssignment::MacosNative(_) => scaleset_runner::to_action_result(
            id,
            Err(RunFailure::unverified(ActionError::coded(
                TARGET_MISMATCH_CODE,
                "ci.scaleset_run target 'macos_native' is not supported on a Linux Incus Orbit Agent",
            ))),
        ),
    }
}

fn run_request(ctx: &Context, id: Uuid, request: RunRequest) -> ActionResult {
    if let Err(msg) = request.validate() {
        return scaleset_runner::to_action_result(
            id,
            Err(RunFailure::unverified(ActionError::coded(
                "ci.scaleset_input_invalid",
                msg,
            ))),
        );
    }
    let target = match resolve_target(ctx) {
        Ok(target) => target,
        Err(err) => return scaleset_runner::to_action_result(id, Err(RunFailure::unverified(err))),
    };
    let cancel = cancellation::signal().unwrap_or_default();
    let outcome = scaleset_runner::execute(&target, &request, &cancel);
    scaleset_runner::to_action_result(id, outcome)
}

#[cfg(test)]
mod tests {
    use orbit_proto::scaleset::{
        DEFAULT_CLEANUP_TIMEOUT_SECONDS, DEFAULT_JOB_TIMEOUT_SECONDS, JitConfig, MacosRunRequest,
        ResourceLimits,
    };
    use serde_json::json;

    use super::*;

    #[test]
    fn linux_executor_rejects_macos_native_assignment_and_zeroizes_params() {
        let ctx = crate::executor::tests::ctx();
        let canary = "LINUX_WRONG_TARGET_JIT_CANARY_778899";
        let assignment = RunAssignment::MacosNative(MacosRunRequest {
            run_id: "mac-wrong-1".into(),
            runner_name: "orbit-ci-mac-1".into(),
            jit_config: JitConfig::try_new(canary.into()).unwrap(),
            timeout_seconds: DEFAULT_JOB_TIMEOUT_SECONDS,
            cleanup_timeout_seconds: DEFAULT_CLEANUP_TIMEOUT_SECONDS,
        });
        let mut params = serde_json::to_value(&assignment).unwrap();
        let id = Uuid::new_v4();
        let res = run_owned_action(&ctx, id, &mut params);

        assert!(!res.ok);
        assert_eq!(res.error_code.as_deref(), Some(TARGET_MISMATCH_CODE));
        assert!(
            res.output.is_null(),
            "wrong target refusal must not attach cleanup evidence"
        );
        assert!(
            params.is_null(),
            "owned params must be zeroized and cleared"
        );
        assert!(!format!("{res:?}").contains(canary));
    }

    #[test]
    fn linux_executor_accepts_flat_and_tagged_linux_assignments_and_rejects_polluted_macos() {
        let ctx = crate::executor::tests::ctx();
        let canary = "LINUX_COMPAT_JIT_CANARY_445566";
        let base = RunRequest {
            run_id: "linux-compat-1".into(),
            // Invalid container_name so validation fails cleanly before touching host Incus.
            container_name: "not-orbit-ci".into(),
            runner_name: "orbit-ci-linux-1".into(),
            image_alias: "orbit-ci-runner-2.339.0".into(),
            image_fingerprint: "a".repeat(64),
            jit_config: JitConfig::try_new(canary.into()).unwrap(),
            limits: ResourceLimits::default(),
            timeout_seconds: DEFAULT_JOB_TIMEOUT_SECONDS,
            cleanup_timeout_seconds: DEFAULT_CLEANUP_TIMEOUT_SECONDS,
        };

        // 1. Existing flat Linux wire format (no `target` field).
        let mut flat = serde_json::to_value(&base).unwrap();
        assert!(flat.get("target").is_none());
        let flat_res = run_owned_action(&ctx, Uuid::new_v4(), &mut flat);
        assert!(!flat_res.ok);
        assert_eq!(
            flat_res.error_code.as_deref(),
            Some("ci.scaleset_input_invalid")
        );
        assert!(
            flat_res
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("container_name")),
            "{flat_res:?}"
        );
        assert!(flat.is_null());
        assert!(!format!("{flat_res:?}").contains(canary));

        // 2. Explicit `"target": "linux_incus"` format.
        let mut tagged = serde_json::to_value(&base).unwrap();
        tagged["target"] = json!("linux_incus");
        let tagged_res = run_owned_action(&ctx, Uuid::new_v4(), &mut tagged);
        assert!(!tagged_res.ok);
        assert_eq!(
            tagged_res.error_code.as_deref(),
            Some("ci.scaleset_input_invalid")
        );
        assert!(
            tagged_res
                .error
                .as_deref()
                .is_some_and(|msg| msg.contains("container_name")),
            "{tagged_res:?}"
        );
        assert!(tagged.is_null());

        // 3. `macos_native` with invented Incus metadata fails deserialization cleanly.
        let mut polluted = json!({
            "target": "macos_native",
            "run_id": "mac-bad-1",
            "runner_name": "orbit-ci-mac-1",
            "container_name": "orbit-ci-invented",
            "jit_config": canary,
            "timeout_seconds": DEFAULT_JOB_TIMEOUT_SECONDS,
            "cleanup_timeout_seconds": DEFAULT_CLEANUP_TIMEOUT_SECONDS,
        });
        let polluted_res = run_owned_action(&ctx, Uuid::new_v4(), &mut polluted);
        assert!(!polluted_res.ok);
        assert_eq!(
            polluted_res.error_code.as_deref(),
            Some("ci.scaleset_input_invalid")
        );
        assert!(polluted.is_null());
        assert!(!format!("{polluted_res:?}").contains(canary));
    }
}
