//! A Project's setup steps: named bash commands that `instance.create` runs in each new Instance, in order, as `agent`
//! in the application folder. Names are unique tokens, and every step list keeps one rule ([`check_timeout`],
//! [`check_list`]): a step runs for 1 to 900 seconds (240 by default for a setup step), a list holds at most 32 steps
//! whose timeouts total at most 3,600 seconds. Commands may hold secrets and show in full only to callers with the
//! token. A step's `inputs` name workspace paths (Orbit's deploy step `inputs`): a
//! deploy runs the step again only when one of their Git object IDs or its command changed. A step without inputs runs on
//! every new commit.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
};
use orbit_proto::step_limits::{self, MAX_SETUP_INPUT_BYTES, MAX_SETUP_INPUTS, normalize_input};
use serde::Deserialize;
use serde_json::json;

use crate::{
    api::{ApiError, ApiResult, data, projects::find_project},
    db::instances::{self as idb, SetupStep},
};

pub const DEFAULT_TIMEOUT: i64 = 240;
/// The longest one step of any list runs, in seconds.
pub const MAX_TIMEOUT: i64 = step_limits::MAX_TIMEOUT_SECONDS as i64;
/// The longest any whole list runs, in seconds.
pub const MAX_TOTAL_TIMEOUT: i64 = step_limits::MAX_TOTAL_SECONDS as i64;
pub const MAX_STEPS: usize = step_limits::MAX_STEPS;
pub const MAX_COMMAND: usize = 4096;
const LABEL: &str = "setup step";

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "instance:setup-step:list",
        "/projects/{project}/setup-steps",
        list,
    );
    route.post(
        "instance:setup-step:create",
        "/projects/{project}/setup-steps",
        create,
    );
    route.patch(
        "instance:setup-step:update",
        "/projects/{project}/setup-steps/{step}",
        update,
    );
    route.delete(
        "instance:setup-step:destroy",
        "/projects/{project}/setup-steps/{step}",
        destroy,
    );
    route.http_only("instance:setup-step:list");
    route.http_only("instance:setup-step:create");
    route.http_only("instance:setup-step:update");
    route.http_only("instance:setup-step:destroy");
}

/// A step of an ordered, named list: setup, teardown and dev deploy steps.
pub(crate) trait ListStep: Clone {
    fn name(&self) -> &str;
    fn timeout(&self) -> i64;
}

impl ListStep for SetupStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

impl ListStep for crate::db::steps::TeardownStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

impl ListStep for crate::db::steps::DevDeployStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
}

/// A step name: 1 to 63 lowercase letters, digits or inner hyphens (Orbit's lifecycle step name).
pub(crate) fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

fn check_command(c: &str) -> Result<(), ApiError> {
    if c.is_empty() || c.chars().count() > MAX_COMMAND || c.contains('\0') {
        return Err(ApiError::validation(
            "command",
            format!("must be 1 to {MAX_COMMAND} characters without NUL"),
        ));
    }
    Ok(())
}

/// At most 32 distinct paths relative to the workspace's root, without `.`, `..`, empty parts or control characters.
fn check_inputs(inputs: &[String]) -> Result<Vec<String>, ApiError> {
    let invalid = || {
        ApiError::validation(
            "inputs",
            format!(
                "at most {MAX_SETUP_INPUTS} distinct paths relative to the workspace, without . or .. parts"
            ),
        )
    };
    if inputs.len() > MAX_SETUP_INPUTS {
        return Err(invalid());
    }
    let mut normalized = Vec::with_capacity(inputs.len());
    for path in inputs {
        let path = normalize_input(path, MAX_SETUP_INPUT_BYTES)
            .ok_or_else(invalid)?
            .to_owned();
        if normalized.contains(&path) {
            return Err(invalid());
        }
        normalized.push(path);
    }
    Ok(normalized)
}

/// One step's timeout: 1 to 900 seconds, for every step list.
pub(crate) fn check_timeout(t: i64) -> Result<(), ApiError> {
    if !(1..=MAX_TIMEOUT).contains(&t) {
        return Err(ApiError::validation(
            "timeout_seconds",
            format!("must be between 1 and {MAX_TIMEOUT}"),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
    command: String,
    timeout_seconds: Option<i64>,
    #[serde(default)]
    inputs: Vec<String>,
    before: Option<String>,
    after: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    command: Option<String>,
    timeout_seconds: Option<i64>,
    inputs: Option<Vec<String>>,
    before: Option<String>,
    after: Option<String>,
}

fn index_of<T: ListStep>(steps: &[T], name: &str, what: &str) -> Result<usize, ApiError> {
    steps
        .iter()
        .position(|s| s.name() == name)
        .ok_or_else(|| ApiError::validation(what, format!("the step {name} is unknown")))
}

/// Puts `step` before or after the named step, or at the end. `label` names the list's steps, as `setup step`.
pub(crate) fn place<T: ListStep>(
    steps: &mut Vec<T>,
    step: T,
    before: Option<&str>,
    after: Option<&str>,
    label: &str,
) -> Result<(), ApiError> {
    if steps.iter().any(|s| s.name() == step.name()) {
        return Err(ApiError::validation(
            "name",
            format!("the {label} names must be unique"),
        ));
    }
    let at = match (before, after) {
        (Some(_), Some(_)) => {
            return Err(ApiError::validation(
                "before",
                "provide only one of before or after",
            ));
        }
        (Some(b), None) => index_of(steps, b, "before")?,
        (None, Some(a)) => index_of(steps, a, "after")? + 1,
        (None, None) => steps.len(),
    };
    steps.insert(at, step);
    Ok(())
}

/// A whole step list, for every list: at most 32 steps whose timeouts total at most 3,600 seconds. `label` names the
/// list's steps, as `setup step`.
pub(crate) fn check_list(
    timeouts: impl ExactSizeIterator<Item = i64>,
    label: &str,
) -> Result<(), ApiError> {
    if timeouts.len() > MAX_STEPS {
        return Err(ApiError::validation(
            "steps",
            format!("the {label} list holds at most {MAX_STEPS} steps"),
        ));
    }
    let total: i64 = timeouts.sum();
    if total > MAX_TOTAL_TIMEOUT {
        return Err(ApiError::validation(
            "timeout_seconds",
            format!("the {label} timeouts total {total}s, more than {MAX_TOTAL_TIMEOUT}s"),
        ));
    }
    Ok(())
}

fn not_found(name: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "setup_step.not_found",
        format!("setup step {name} not found"),
    )
}

async fn list(Path(project): Path<String>) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(idb::setup_steps(p.id).await?))
}

async fn create(
    Path(project): Path<String>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        if !valid_name(&b.name) {
            return Err(ApiError::validation(
                "name",
                "must be 1 to 63 lowercase letters, digits or inner hyphens",
            ));
        }
        check_command(&b.command)?;
        let timeout = b.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
        check_timeout(timeout)?;
        let inputs = check_inputs(&b.inputs)?;
        let step = SetupStep {
            name: b.name.clone(),
            command: b.command,
            timeout_seconds: timeout,
            inputs,
        };
        let mut steps = idb::setup_steps(p.id).await?;
        place(
            &mut steps,
            step.clone(),
            b.before.as_deref(),
            b.after.as_deref(),
            LABEL,
        )?;
        check_list(steps.iter().map(ListStep::timeout), LABEL)?;
        idb::save_setup_steps(p.id, &steps).await?;
        Ok(data(step))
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
            && b.inputs.is_none()
            && b.before.is_none()
            && b.after.is_none()
        {
            return Err(ApiError::validation("body", "provide at least one change"));
        }
        if let Some(c) = &b.command {
            check_command(c)?;
        }
        if let Some(t) = b.timeout_seconds {
            check_timeout(t)?;
        }
        let inputs = b.inputs.as_deref().map(check_inputs).transpose()?;
        let mut steps = idb::setup_steps(p.id).await?;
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
        check_list(steps.iter().map(ListStep::timeout), LABEL)?;
        idb::save_setup_steps(p.id, &steps).await?;
        Ok(data(step))
    })
    .await
}

async fn destroy(Path((project, name)): Path<(String, String)>) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let mut steps = idb::setup_steps(p.id).await?;
        let at = steps
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| not_found(&name))?;
        let removed = steps.remove(at);
        idb::save_setup_steps(p.id, &steps).await?;
        Ok(data(json!(removed)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &str, t: i64) -> SetupStep {
        SetupStep {
            name: name.into(),
            command: "true".into(),
            timeout_seconds: t,
            inputs: Vec::new(),
        }
    }

    #[test]
    fn inputs_are_distinct_workspace_paths() {
        assert!(check_inputs(&["composer.lock".into(), "apps/web/package.json".into()]).is_ok());
        for bad in ["/etc/passwd", "../x", "a//b", "a/./b", ""] {
            assert!(check_inputs(&[bad.into()]).is_err(), "{bad}");
        }
        assert!(check_inputs(&["a".into(), "a".into()]).is_err());
        assert!(check_inputs(&vec!["a".to_owned(); 33]).is_err());
    }

    #[test]
    fn place_puts_steps_before_after_or_last() {
        let mut steps = vec![step("a", 1), step("c", 1)];
        place(&mut steps, step("b", 1), Some("c"), None, LABEL).unwrap();
        place(&mut steps, step("d", 1), None, Some("c"), LABEL).unwrap();
        place(&mut steps, step("e", 1), None, None, LABEL).unwrap();
        let names: Vec<_> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e"]);
        assert!(place(&mut steps, step("a", 1), None, None, LABEL).is_err());
        assert!(place(&mut steps, step("f", 1), Some("a"), Some("b"), LABEL).is_err());
        assert!(place(&mut steps, step("f", 1), Some("zz"), None, LABEL).is_err());
    }

    /// Every step list keeps one rule: 900 s a step, 3,600 s and 32 steps a list; no 540 s cap.
    #[test]
    fn a_step_runs_at_most_900_seconds_and_a_list_at_most_an_hour() {
        assert!(check_timeout(900).is_ok());
        assert!(check_timeout(541).is_ok());
        assert!(check_timeout(901).is_err() && check_timeout(0).is_err());
        let hour = [900, 900, 900, 900];
        assert!(check_list(hour.into_iter(), LABEL).is_ok());
        let err = check_list([900, 900, 900, 900, 1].into_iter(), LABEL).unwrap_err();
        assert!(format!("{err:?}").contains("3601s"), "{err:?}");
        assert!(check_list(std::iter::repeat_n(1, 32), LABEL).is_ok());
        assert!(check_list(std::iter::repeat_n(1, 33), LABEL).is_err());
    }
}
