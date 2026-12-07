//! A Project's setup steps: named bash commands that `instance.run_steps` runs in each new Instance, in order, as
//! `agent` in the application folder. Rules follow Orbit's `LifecycleStep` and `ProjectLifecycleStepStore`: names are
//! unique tokens, a step runs for 1 to 540 seconds (240 by default), a list holds at most 32 steps, and its total may
//! reach 540 seconds, or stay where it was when it was over that already. Commands may hold secrets and show in full
//! only to callers with the token, as in Orbit. A step's `inputs` name workspace paths (Orbit's deploy step `inputs`): a
//! deploy runs the step again only when one of their Git object IDs or its command changed. A step without inputs runs on
//! every new commit.

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
};
use laravel::routing::Router;
use serde::Deserialize;
use serde_json::json;

use crate::{
    api::{ApiError, ApiResult, data, projects::find_project},
    db::instances::{self as idb, SetupStep},
};

pub const DEFAULT_TIMEOUT: i64 = 240;
pub const MAX_TIMEOUT: i64 = 540;
pub const MAX_STEPS: usize = 32;
pub const MAX_COMMAND: usize = 4096;
pub const MAX_INPUTS: usize = 32;
const LABEL: &str = "setup step";

pub fn routes(route: &mut Router) {
    route.get("/projects/{project}/setup-steps", list);
    route.post("/projects/{project}/setup-steps", create);
    route.patch("/projects/{project}/setup-steps/{step}", update);
    route.delete("/projects/{project}/setup-steps/{step}", destroy);
}

/// A step of an ordered, named list: setup, teardown and dev deploy steps.
pub(crate) trait ListStep: Clone {
    fn name(&self) -> &str;
    fn timeout(&self) -> i64;
    fn set_timeout(&mut self, seconds: i64);
}

impl ListStep for SetupStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
    fn set_timeout(&mut self, seconds: i64) {
        self.timeout_seconds = seconds;
    }
}

impl ListStep for crate::db::steps::TeardownStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
    fn set_timeout(&mut self, seconds: i64) {
        self.timeout_seconds = seconds;
    }
}

impl ListStep for crate::db::steps::DevDeployStep {
    fn name(&self) -> &str {
        &self.name
    }
    fn timeout(&self) -> i64 {
        self.timeout_seconds
    }
    fn set_timeout(&mut self, seconds: i64) {
        self.timeout_seconds = seconds;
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
        return Err(ApiError::validation(format!(
            "command: must be 1 to {MAX_COMMAND} characters without NUL"
        )));
    }
    Ok(())
}

/// At most 32 distinct paths relative to the workspace's root, without `.`, `..`, empty inner parts or control
/// characters. A single trailing `/` is normalized through [`orbit_proto::normalize_step_input`].
fn check_inputs(inputs: &[String]) -> Result<Vec<String>, ApiError> {
    if inputs.len() > MAX_INPUTS {
        return Err(ApiError::validation(format!(
            "inputs: at most {MAX_INPUTS} distinct paths relative to the workspace, without . or .. parts"
        )));
    }
    let mut normalized = Vec::with_capacity(inputs.len());
    for raw in inputs {
        let Some(clean) = orbit_proto::normalize_step_input(raw, 1024) else {
            return Err(ApiError::validation(format!(
                "inputs: at most {MAX_INPUTS} distinct paths relative to the workspace, without . or .. parts"
            )));
        };
        normalized.push(clean.to_owned());
    }
    if normalized
        .iter()
        .enumerate()
        .any(|(i, p)| normalized[..i].contains(p))
    {
        return Err(ApiError::validation(format!(
            "inputs: at most {MAX_INPUTS} distinct paths relative to the workspace, without . or .. parts"
        )));
    }
    Ok(normalized)
}

pub(crate) fn check_timeout(t: i64) -> Result<(), ApiError> {
    if !(1..=MAX_TIMEOUT).contains(&t) {
        return Err(ApiError::validation(format!(
            "timeout_seconds: must be between 1 and {MAX_TIMEOUT}"
        )));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rebalance {
    name: String,
    timeout_seconds: i64,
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
    #[serde(default)]
    rebalance: Vec<Rebalance>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    command: Option<String>,
    timeout_seconds: Option<i64>,
    inputs: Option<Vec<String>>,
    before: Option<String>,
    after: Option<String>,
    #[serde(default)]
    rebalance: Vec<Rebalance>,
}

fn index_of<T: ListStep>(steps: &[T], name: &str, what: &str) -> Result<usize, ApiError> {
    steps
        .iter()
        .position(|s| s.name() == name)
        .ok_or_else(|| ApiError::validation(format!("{what}: the step {name} is unknown")))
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
        return Err(ApiError::validation(format!(
            "name: the {label} names must be unique"
        )));
    }
    let at = match (before, after) {
        (Some(_), Some(_)) => {
            return Err(ApiError::validation("provide only one of before or after"));
        }
        (Some(b), None) => index_of(steps, b, "before")?,
        (None, Some(a)) => index_of(steps, a, "after")? + 1,
        (None, None) => steps.len(),
    };
    steps.insert(at, step);
    Ok(())
}

/// Sets other steps' timeouts in the same write, so a full list can make room.
pub(crate) fn rebalance<T: ListStep>(
    steps: &mut [T],
    target: &str,
    changes: &[Rebalance],
) -> Result<(), ApiError> {
    if changes.len() > MAX_STEPS {
        return Err(ApiError::validation(format!(
            "rebalance: at most {MAX_STEPS} entries"
        )));
    }
    for (i, c) in changes.iter().enumerate() {
        if c.name == target || changes[..i].iter().any(|o| o.name == c.name) {
            return Err(ApiError::validation(
                "rebalance: each rebalanced step must be another step in the list, named once",
            ));
        }
        check_timeout(c.timeout_seconds)?;
        let at = index_of(steps, &c.name, "rebalance")?;
        steps[at].set_timeout(c.timeout_seconds);
    }
    Ok(())
}

fn total<T: ListStep>(steps: &[T]) -> i64 {
    steps.iter().map(ListStep::timeout).sum()
}

/// At most 32 steps, and a total within 540 s unless the write does not raise an older, larger total.
pub(crate) fn check_list<T: ListStep>(
    steps: &[T],
    previous: &[T],
    label: &str,
) -> Result<(), ApiError> {
    if steps.len() > MAX_STEPS {
        return Err(ApiError::validation(format!(
            "the {label} list has too many steps"
        )));
    }
    let t = total(steps);
    if t > MAX_TIMEOUT && t > total(previous) {
        return Err(ApiError::validation(format!(
            "the {label} timeouts total {t}s, more than {MAX_TIMEOUT}s"
        )));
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
                "name: must be 1 to 63 lowercase letters, digits or inner hyphens",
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
        let previous = idb::setup_steps(p.id).await?;
        let mut steps = previous.clone();
        place(
            &mut steps,
            step.clone(),
            b.before.as_deref(),
            b.after.as_deref(),
            LABEL,
        )?;
        rebalance(&mut steps, &b.name, &b.rebalance)?;
        check_list(&steps, &previous, LABEL)?;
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
            && b.rebalance.is_empty()
        {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "setup_step.update_required",
                "provide at least one change",
            ));
        }
        if let Some(c) = &b.command {
            check_command(c)?;
        }
        if let Some(t) = b.timeout_seconds {
            check_timeout(t)?;
        }
        let inputs = b.inputs.as_deref().map(check_inputs).transpose()?;
        let previous = idb::setup_steps(p.id).await?;
        let mut steps = previous.clone();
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
        rebalance(&mut steps, &name, &b.rebalance)?;
        check_list(&steps, &previous, LABEL)?;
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
        assert_eq!(
            check_inputs(&[
                "composer.lock".into(),
                "apps/web/package.json".into(),
                "apps/web/".into()
            ])
            .unwrap(),
            vec!["composer.lock", "apps/web/package.json", "apps/web"]
        );
        assert!(check_inputs(&["apps/web".into(), "apps/web/".into()]).is_err());
        for bad in [
            "/",
            "/etc/passwd",
            "../x",
            "a//b",
            "apps/web//",
            "a/./b",
            "",
        ] {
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

    #[test]
    fn totals_may_not_grow_past_the_limit() {
        let previous = vec![step("a", 300)];
        let mut steps = previous.clone();
        steps.push(step("b", 300));
        assert!(check_list(&steps, &previous, LABEL).is_err());
        rebalance(
            &mut steps,
            "b",
            &[Rebalance {
                name: "a".into(),
                timeout_seconds: 200,
            }],
        )
        .unwrap();
        assert!(check_list(&steps, &previous, LABEL).is_ok());
        // A list already over the limit may shrink.
        let over = vec![step("a", 540), step("b", 100)];
        assert!(check_list(&[step("a", 540), step("b", 50)], &over, LABEL).is_ok());
        assert!(
            rebalance(
                &mut steps,
                "b",
                &[Rebalance {
                    name: "b".into(),
                    timeout_seconds: 1
                }]
            )
            .is_err()
        );
    }
}
