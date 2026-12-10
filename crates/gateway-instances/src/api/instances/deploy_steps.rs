//! A production Instance's deploy steps (`instance:deploy-step:*`): named bash commands a release runs as `agent` in the
//! application folder, `before_activation` in preparation before the switch, or `after_activation` in the new live
//! after the public check. Rules follow Orbit's `InstanceDeployStepStore` and its requests: names are unique tokens, a
//! step runs for 1 to 900 seconds (300 by default), an Instance holds at most 32 steps whose timeouts total at most
//! 3,600 seconds, and `before` or `after` names a step of the same phase. A command is 1 to 16 KiB without NUL and not
//! blank; it is a secret, stored encrypted. The steps run at the next `instance:deploy`; a change here runs nothing.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Deserializer};

use super::{find, status};
use crate::{
    api::{
        ApiError, ApiResult, data,
        instances::setup_steps::{check_inputs, check_timeout, valid_name},
    },
    db::{
        instances::Instance,
        steps::{self as sdb, DeployStep, phase},
    },
};

pub const DEFAULT_TIMEOUT: i64 = 300;
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:deploy-step:list",
        "/instances/{instance}/deploy-steps",
        list,
    );
    route.post(
        "instance:deploy-step:create",
        "/instances/{instance}/deploy-steps",
        create,
    );
    route.patch(
        "instance:deploy-step:update",
        "/instances/{instance}/deploy-steps/{step}",
        update,
    );
    route.delete(
        "instance:deploy-step:destroy",
        "/instances/{instance}/deploy-steps/{step}",
        destroy,
    );
    route.http_only("instance:deploy-step:list");
    route.http_only("instance:deploy-step:create");
    route.http_only("instance:deploy-step:update");
    route.http_only("instance:deploy-step:destroy");
}

/// A production or development default Instance that is creating or active, with a deployment branch.
pub(super) fn deployable(i: &Instance) -> Result<(), ApiError> {
    check_deployable(
        i,
        i.supports_deploy(),
        "a production or development default Instance",
    )
}

/// The deploy steps, deployment configuration and source endpoints apply to production releases.
pub(super) fn production_deployable(i: &Instance) -> Result<(), ApiError> {
    check_deployable(i, i.is_production(), "a production Instance")
}

fn check_deployable(i: &Instance, eligible: bool, required: &str) -> Result<(), ApiError> {
    if !eligible
        || !matches!(i.status.as_str(), status::CREATING | status::ACTIVE)
        || i.deployment_branch().is_none()
    {
        return Err(ApiError::conflict(
            "deployment_config.unavailable",
            format!(
                "instance {} must be {required} in creating or active status with a deployment branch",
                i.id
            ),
        ));
    }
    Ok(())
}

fn check_command(c: &str) -> Result<(), ApiError> {
    if c.trim().is_empty() || c.len() > MAX_COMMAND_BYTES || c.contains('\0') {
        return Err(ApiError::validation(
            "command",
            format!("must be 1 to {MAX_COMMAND_BYTES} bytes without NUL, and not blank"),
        ));
    }
    Ok(())
}

fn check_phase(p: &str) -> Result<(), ApiError> {
    if p != phase::BEFORE && p != phase::AFTER {
        return Err(ApiError::validation(
            "phase",
            "must be before_activation or after_activation",
        ));
    }
    Ok(())
}

/// The step list rule every list keeps ([`super::setup_steps::check_list`]).
fn check_list(steps: &[DeployStep]) -> Result<(), ApiError> {
    super::setup_steps::check_list(steps.iter().map(|s| s.timeout_seconds), "deploy step")
}

/// Puts `step` before or after a step of its own phase, or at the end of its phase. The list stays in run order:
/// `before_activation` steps first.
fn place(
    steps: &mut Vec<DeployStep>,
    step: DeployStep,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<(), ApiError> {
    if steps.iter().any(|s| s.name == step.name) {
        return Err(ApiError::validation(
            "name",
            "the deploy step names must be unique",
        ));
    }
    let anchor = |name: &str, key: &str| {
        steps
            .iter()
            .position(|s| s.name == name && s.phase == step.phase)
            .ok_or_else(|| {
                ApiError::validation(
                    key,
                    format!("{name} is no deploy step of phase {}", step.phase),
                )
            })
    };
    let at = match (before, after) {
        (Some(_), Some(_)) => {
            return Err(ApiError::validation(
                "before",
                "provide only one of before or after",
            ));
        }
        (Some(b), None) => anchor(b, "before")?,
        (None, Some(a)) => anchor(a, "after")? + 1,
        (None, None) => {
            let before_count = steps.iter().filter(|s| s.phase == phase::BEFORE).count();
            if step.phase == phase::BEFORE {
                before_count
            } else {
                steps.len()
            }
        }
    };
    steps.insert(at, step);
    Ok(())
}

/// An empty string is read as omitted, as Orbit's CLI does.
fn given(v: Option<String>) -> Option<String> {
    v.filter(|s| !s.is_empty())
}

/// A member that may be `null`: absent is `None`, `null` is `Some(None)`.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

fn check_phase_inputs(phase_name: &str, inputs: &[String]) -> Result<(), ApiError> {
    if phase_name == phase::AFTER && !inputs.is_empty() {
        return Err(ApiError::validation(
            "inputs",
            "inputs are only supported for before_activation steps",
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    command: String,
    phase: Option<String>,
    timeout_seconds: Option<i64>,
    required: Option<bool>,
    #[serde(default, deserialize_with = "nullable")]
    inputs: Option<Option<Vec<String>>>,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    command: Option<String>,
    phase: Option<String>,
    timeout_seconds: Option<i64>,
    required: Option<bool>,
    /// Absent keeps the stored inputs; `null` or `[]` clears them.
    #[serde(default, deserialize_with = "nullable")]
    inputs: Option<Option<Vec<String>>>,
    before: Option<String>,
    after: Option<String>,
}

fn not_found(name: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "deploy_step.not_found",
        format!("deploy step {name} not found"),
    )
}

async fn list(Path(id): Path<String>) -> ApiResult {
    let i = find(&id).await?;
    production_deployable(&i)?;
    Ok(data(sdb::deploy_steps(i.id).await?))
}

async fn create(
    Path(id): Path<String>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let i = find(&id).await?;
        production_deployable(&i)?;
        let Json(b) = body?;
        if !valid_name(&b.name) {
            return Err(ApiError::validation(
                "name",
                "must be 1 to 63 lowercase letters, digits or inner hyphens",
            ));
        }
        check_command(&b.command)?;
        let phase = given(b.phase).unwrap_or_else(|| phase::BEFORE.into());
        check_phase(&phase)?;
        let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
        check_timeout(timeout)?;
        let inputs = check_inputs(&b.inputs.flatten().unwrap_or_default())?;
        check_phase_inputs(&phase, &inputs)?;
        let step = DeployStep {
            name: b.name,
            phase,
            command: b.command,
            timeout_seconds: timeout,
            required: b.required.unwrap_or(true),
            inputs,
        };
        let mut steps = sdb::deploy_steps(i.id).await?;
        place(
            &mut steps,
            step.clone(),
            given(b.before).as_deref(),
            given(b.after).as_deref(),
        )?;
        check_list(&steps)?;
        sdb::save_deploy_steps(i.id, &steps).await?;
        Ok((StatusCode::CREATED, data(step)).into_response())
    })
    .await
}

async fn update(
    Path((id, name)): Path<(String, String)>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let i = find(&id).await?;
        production_deployable(&i)?;
        let Json(b) = body?;
        let (before, after, new_phase) = (given(b.before), given(b.after), given(b.phase));
        if b.command.as_deref().is_none_or(str::is_empty)
            && new_phase.is_none()
            && b.timeout_seconds.is_none()
            && b.required.is_none()
            && b.inputs.is_none()
            && before.is_none()
            && after.is_none()
        {
            return Err(ApiError::validation(
                "body",
                "provide at least one of command, phase, timeout_seconds, required, inputs, before or after",
            ));
        }
        let inputs = b
            .inputs
            .map(|inputs| check_inputs(&inputs.unwrap_or_default()))
            .transpose()?;
        let mut steps = sdb::deploy_steps(i.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let mut step = steps.remove(at);
        if let Some(c) = b.command.filter(|c| !c.is_empty()) {
            check_command(&c)?;
            step.command = c;
        }
        if let Some(t) = b.timeout_seconds {
            check_timeout(t)?;
            step.timeout_seconds = t;
        }
        if let Some(r) = b.required {
            step.required = r;
        }
        if let Some(inputs) = inputs {
            step.inputs = inputs;
        }
        let moved = new_phase.as_deref().is_some_and(|p| p != step.phase);
        if let Some(p) = new_phase {
            check_phase(&p)?;
            step.phase = p;
        }
        check_phase_inputs(&step.phase, &step.inputs)?;
        if before.is_none() && after.is_none() && !moved {
            steps.insert(at, step.clone());
        } else {
            place(&mut steps, step.clone(), before.as_deref(), after.as_deref())?;
        }
        check_list(&steps)?;
        sdb::save_deploy_steps(i.id, &steps).await?;
        Ok(data(step))
    })
    .await
}

async fn destroy(Path((id, name)): Path<(String, String)>) -> ApiResult {
    crate::api::transaction(async move || {
        let i = find(&id).await?;
        production_deployable(&i)?;
        let mut steps = sdb::deploy_steps(i.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let removed = steps.remove(at);
        sdb::save_deploy_steps(i.id, &steps).await?;
        Ok(data(removed))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, phase: &str, t: i64) -> DeployStep {
        DeployStep {
            name: name.into(),
            phase: phase.into(),
            command: "true".into(),
            timeout_seconds: t,
            required: true,
            inputs: Vec::new(),
        }
    }

    fn names(steps: &[DeployStep]) -> Vec<&str> {
        steps.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn a_step_goes_to_the_end_of_its_phase_or_next_to_a_step_of_the_same_phase() {
        let mut steps = vec![
            step("composer", phase::BEFORE, 1),
            step("warm", phase::AFTER, 1),
        ];
        place(&mut steps, step("migrate", phase::BEFORE, 1), None, None).unwrap();
        assert_eq!(names(&steps), ["composer", "migrate", "warm"]);
        place(
            &mut steps,
            step("cache", phase::AFTER, 1),
            Some("warm"),
            None,
        )
        .unwrap();
        assert_eq!(names(&steps), ["composer", "migrate", "cache", "warm"]);
        place(
            &mut steps,
            step("npm", phase::BEFORE, 1),
            None,
            Some("composer"),
        )
        .unwrap();
        assert_eq!(
            names(&steps),
            ["composer", "npm", "migrate", "cache", "warm"]
        );
        // A placement step must be in the step's phase.
        assert!(place(&mut steps, step("x", phase::BEFORE, 1), Some("warm"), None).is_err());
        assert!(
            place(
                &mut steps,
                step("x", phase::BEFORE, 1),
                Some("npm"),
                Some("npm")
            )
            .is_err()
        );
        assert!(place(&mut steps, step("npm", phase::AFTER, 1), None, None).is_err());
    }

    #[test]
    fn limits_follow_orbit() {
        let full: Vec<_> = (0..4)
            .map(|n| step(&format!("s{n}"), phase::BEFORE, 900))
            .collect();
        assert!(check_list(&full).is_ok());
        let mut over = full.clone();
        over.push(step("one-more", phase::AFTER, 1));
        assert!(check_list(&over).is_err());
        let many: Vec<_> = (0..33)
            .map(|n| step(&format!("s{n}"), phase::BEFORE, 1))
            .collect();
        assert!(check_list(&many).is_err() && check_list(&many[..32]).is_ok());
        assert!(
            check_timeout(900).is_ok() && check_timeout(0).is_err() && check_timeout(901).is_err()
        );
        assert!(check_command("  ").is_err() && check_command("a\0b").is_err());
        assert!(check_command(&"x".repeat(MAX_COMMAND_BYTES)).is_ok());
        assert!(check_command(&"x".repeat(MAX_COMMAND_BYTES + 1)).is_err());
        assert!(check_phase("before_activation").is_ok() && check_phase("after").is_err());
        assert!(check_phase_inputs(phase::BEFORE, &["composer.lock".into()]).is_ok());
        assert!(check_phase_inputs(phase::AFTER, &[]).is_ok());
        assert!(check_phase_inputs(phase::AFTER, &["composer.lock".into()]).is_err());
    }
}
