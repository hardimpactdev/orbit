//! A Project's dev deploy steps: named bash commands that `instance.deploy` runs in its dev default, in order, as
//! `agent` in the workspace root, before the seed is taken again. Rules follow Orbit's `DevelopmentDeployStep`,
//! `ProjectDevelopmentDeployStepStore` and its requests: names are unique tokens, a step runs for 1 to 900 seconds (300
//! by default), a list holds at most 32 steps whose timeouts total at most 3,600 seconds. A step that is not `required`
//! may fail: the deploy records its exit code and goes on. A step's `inputs` name at most 16 workspace paths: a deploy
//! runs the step again only when one of their Git object IDs or its command changed. A command is 1 to 16 KiB without
//! NUL, a secret: it is stored encrypted and shown in full only to callers with the token, as in Orbit.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use laravel::routing::Router;
use serde::{Deserialize, Deserializer};

use super::find_project;
use crate::{
    api::{
        ApiError, ApiResult, data,
        instances::setup_steps::{MAX_STEPS, place, valid_name},
    },
    db::steps::{self as sdb, DevDeployStep},
};

pub const DEFAULT_TIMEOUT: i64 = 300;
pub const MAX_TIMEOUT: i64 = 900;
pub const MAX_TOTAL_TIMEOUT: i64 = 3600;
pub const MAX_INPUTS: usize = 16;
/// The longest command, in bytes.
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
const LABEL: &str = "development deploy step";

pub fn routes(route: &mut Router) {
    route.get("/projects/{project}/dev-deploy-steps", list);
    route.post("/projects/{project}/dev-deploy-steps", create);
    route.patch("/projects/{project}/dev-deploy-steps/{step}", update);
    route.delete("/projects/{project}/dev-deploy-steps/{step}", destroy);
}

fn check_command(c: &str) -> Result<(), ApiError> {
    if c.is_empty() || c.len() > MAX_COMMAND_BYTES || c.contains('\0') {
        return Err(ApiError::validation(format!(
            "command: must be 1 to {MAX_COMMAND_BYTES} bytes without NUL"
        )));
    }
    Ok(())
}

fn check_timeout(t: i64) -> Result<(), ApiError> {
    if !(1..=MAX_TIMEOUT).contains(&t) {
        return Err(ApiError::validation(format!(
            "timeout_seconds: must be between 1 and {MAX_TIMEOUT}"
        )));
    }
    Ok(())
}

/// Orbit's `DevelopmentDeployStep::validInputs`: at most 16 unique paths of 1 to 255 bytes relative to the workspace,
/// without a leading `/`, a glob character (`*`, `?`, `[`), a control or line separator character, or an empty inner,
/// `.`, or `..` part. A single trailing `/` (such as `"apps/web/"`) is normalized through
/// [`orbit_proto::normalize_step_input`], which the agent shares.
fn check_inputs(inputs: &[String]) -> Result<Vec<String>, ApiError> {
    if inputs.len() > MAX_INPUTS {
        return Err(ApiError::validation(format!(
            "inputs: at most {MAX_INPUTS} paths relative to the workspace, without glob characters or . or .. parts"
        )));
    }
    let mut normalized = Vec::with_capacity(inputs.len());
    for raw in inputs {
        let Some(clean) = orbit_proto::normalize_step_input(raw, 255) else {
            return Err(ApiError::validation(format!(
                "inputs: at most {MAX_INPUTS} paths relative to the workspace, without glob characters or . or .. parts"
            )));
        };
        if clean.contains(['*', '?', '[']) {
            return Err(ApiError::validation(format!(
                "inputs: at most {MAX_INPUTS} paths relative to the workspace, without glob characters or . or .. parts"
            )));
        }
        normalized.push(clean.to_owned());
    }
    if normalized
        .iter()
        .enumerate()
        .any(|(i, p)| normalized[..i].contains(p))
    {
        return Err(ApiError::validation("inputs: the paths must be unique"));
    }
    Ok(normalized)
}

/// At most 32 steps whose timeouts total at most 3,600 seconds.
fn check_list(steps: &[DevDeployStep]) -> Result<(), ApiError> {
    if steps.len() > MAX_STEPS {
        return Err(ApiError::validation(format!(
            "the {LABEL} list has too many steps"
        )));
    }
    let total: i64 = steps.iter().map(|s| s.timeout_seconds).sum();
    if total > MAX_TOTAL_TIMEOUT {
        return Err(ApiError::validation(format!(
            "the {LABEL} timeouts total {total}s, more than {MAX_TOTAL_TIMEOUT}s"
        )));
    }
    Ok(())
}

/// A member that may be `null`: absent is `None`, `null` is `Some(None)`.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    command: String,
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
        "development_deploy_step.not_found",
        format!("development deploy step {name} not found"),
    )
}

async fn list(Path(project): Path<String>) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(sdb::dev_deploy_steps(p.id).await?))
}

async fn create(
    Path(project): Path<String>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        if !valid_name(&b.name) {
            return Err(ApiError::validation(
                "name: must be 1 to 63 lowercase letters, digits or inner hyphens",
            ));
        }
        check_command(&b.command)?;
        let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
        check_timeout(timeout)?;
        let inputs = check_inputs(&b.inputs.flatten().unwrap_or_default())?;
        let step = DevDeployStep {
            name: b.name,
            command: b.command,
            timeout_seconds: timeout,
            required: b.required.unwrap_or(true),
            inputs,
        };
        let mut steps = sdb::dev_deploy_steps(p.id).await?;
        place(
            &mut steps,
            step.clone(),
            b.before.as_deref(),
            b.after.as_deref(),
            LABEL,
        )?;
        check_list(&steps)?;
        sdb::save_dev_deploy_steps(p.id, &steps).await?;
        Ok((StatusCode::CREATED, data(step)).into_response())
    })
    .await
}

async fn update(
    Path((project, name)): Path<(String, String)>,
    body: Result<Json<UpdateBody>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        if b.command.is_none()
            && b.timeout_seconds.is_none()
            && b.required.is_none()
            && b.inputs.is_none()
            && b.before.is_none()
            && b.after.is_none()
        {
            return Err(ApiError::validation(
                "body: provide at least one development deploy step update field",
            ));
        }
        if let Some(c) = &b.command {
            check_command(c)?;
        }
        if let Some(t) = b.timeout_seconds {
            check_timeout(t)?;
        }
        let inputs = match b.inputs {
            Some(Some(i)) => Some(check_inputs(&i)?),
            Some(None) => Some(Vec::new()),
            None => None,
        };
        let mut steps = sdb::dev_deploy_steps(p.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let mut step = steps.remove(at);
        if let Some(c) = b.command {
            step.command = c;
        }
        if let Some(t) = b.timeout_seconds {
            step.timeout_seconds = t;
        }
        if let Some(r) = b.required {
            step.required = r;
        }
        if let Some(i) = inputs {
            step.inputs = i;
        }
        if b.before.is_none() && b.after.is_none() {
            steps.insert(at, step.clone());
        } else {
            place(
                &mut steps,
                step.clone(),
                b.before.as_deref(),
                b.after.as_deref(),
                LABEL,
            )?;
        }
        check_list(&steps)?;
        sdb::save_dev_deploy_steps(p.id, &steps).await?;
        Ok(data(step))
    })
    .await
}

async fn destroy(Path((project, name)): Path<(String, String)>) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let mut steps = sdb::dev_deploy_steps(p.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let removed = steps.remove(at);
        sdb::save_dev_deploy_steps(p.id, &steps).await?;
        Ok(data(removed))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, t: i64) -> DevDeployStep {
        DevDeployStep {
            name: name.into(),
            command: "true".into(),
            timeout_seconds: t,
            required: true,
            inputs: Vec::new(),
        }
    }

    #[test]
    fn inputs_follow_orbits_rule() {
        assert_eq!(
            check_inputs(&[
                "composer.lock".into(),
                "apps/web/package.json".into(),
                "apps/web/".into()
            ])
            .unwrap(),
            vec!["composer.lock", "apps/web/package.json", "apps/web"]
        );
        // Trailing-slash duplicates collide after normalization.
        assert!(check_inputs(&["apps/web".into(), "apps/web/".into()]).is_err());
        for bad in [
            "/",
            "/etc/passwd",
            "../x",
            "a/../b",
            "*.lock",
            "a?",
            "[x]",
            "a\nb",
            "a\u{2028}",
            "a//b",
            "apps/web//",
            "./a",
            "",
        ] {
            assert!(check_inputs(&[bad.into()]).is_err(), "{bad:?}");
        }
        assert!(check_inputs(&["a".repeat(256)]).is_err());
        assert!(check_inputs(&["a".into(), "a".into()]).is_err());
        let many: Vec<String> = (0..17).map(|i| format!("f{i}")).collect();
        assert!(check_inputs(&many).is_err());
        assert!(check_inputs(&many[..16]).is_ok());
    }

    #[test]
    fn a_list_totals_at_most_an_hour_and_32_steps() {
        assert!(
            check_list(&[
                step("a", 900),
                step("b", 900),
                step("c", 900),
                step("d", 900)
            ])
            .is_ok()
        );
        assert!(
            check_list(&[
                step("a", 900),
                step("b", 900),
                step("c", 900),
                step("d", 900),
                step("e", 1)
            ])
            .is_err()
        );
        let many: Vec<_> = (0..33).map(|i| step(&format!("s{i}"), 1)).collect();
        assert!(check_list(&many).is_err());
        assert!(check_list(&many[..32]).is_ok());
        assert!(
            check_timeout(900).is_ok() && check_timeout(901).is_err() && check_timeout(0).is_err()
        );
        assert!(check_command(&"x".repeat(MAX_COMMAND_BYTES)).is_ok());
        assert!(check_command(&"x".repeat(MAX_COMMAND_BYTES + 1)).is_err());
    }
}
