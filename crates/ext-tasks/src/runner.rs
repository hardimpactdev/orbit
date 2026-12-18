//! A macOS runner target: the macOS node and the `VMPal` template a task's Instance is cloned from, instead of a clone of
//! the Project's Linux `default` on an `app-dev` node.
//!
//! A Project names one runner (`task_runner`, with `project:update`), and a task can name its own (`runner`, with
//! `task:create` and `task:update`). Both are `{ "node": "<macOS node>", "vm_template": "<template>" }`, or null. A task's
//! own runner wins; without one the Project's applies; without either the task runs on a Linux Instance as before.
//! The configuration is checked when it is set (`422 validation.failed`), and again when the task starts, because a node
//! can go offline or change after it was configured.

use orbit_extension::{Host, HostResult, MacRunner, Refusal};
use orbit_proto::instance::VmTemplate;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::store;

pub(crate) const PROJECT_SETTING: &str = "task_runner";
/// The longest node name a runner names; a node's name is its agent's NATS identity.
const NODE_MAX: usize = 63;

/// The macOS node and `VMPal` template of a runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Runner {
    pub node: String,
    pub vm_template: String,
}

impl Runner {
    pub(crate) fn from_columns(node: Option<String>, template: Option<String>) -> Option<Self> {
        Some(Self {
            node: node?,
            vm_template: template?,
        })
    }

    /// The runner as the Gateway core takes it.
    pub(crate) fn target(&self) -> MacRunner {
        MacRunner {
            node: self.node.clone(),
            vm_template: VmTemplate {
                name: self.vm_template.clone(),
            },
        }
    }
}

/// How a request changes a runner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// `null`: the task inherits its Project's runner; the Project falls back to a Linux Instance.
    Inherit,
    Set(Runner),
}

impl Change {
    pub(crate) fn runner(self) -> Option<Runner> {
        match self {
            Self::Inherit => None,
            Self::Set(runner) => Some(runner),
        }
    }
}

fn refusal(message: impl Into<String>) -> Refusal {
    Refusal::new(422, "validation.failed", message)
}

/// Reads a runner value: null, or exactly `node` and `vm_template`. Checks the template's shape but not the node, which
/// [`check_node`] looks up.
pub(crate) fn parse(field: &str, value: &Value) -> Result<Change, Refusal> {
    if value.is_null() {
        return Ok(Change::Inherit);
    }
    let Some(map) = value.as_object() else {
        return Err(refusal(format!(
            "{field}: must be an object with node and vm_template, or null"
        )));
    };
    if let Some(unknown) = map
        .keys()
        .find(|key| !matches!(key.as_str(), "node" | "vm_template"))
    {
        return Err(refusal(format!("{field}.{unknown}: is not a runner field")));
    }
    let text = |key: &str| -> Result<&str, Refusal> {
        map.get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| refusal(format!("{field}.{key}: is required and must be a string")))
    };
    let node = text("node")?;
    if node.is_empty() || node.len() > NODE_MAX || node.chars().any(char::is_control) {
        return Err(refusal(format!(
            "{field}.node: must name a macOS node of 1 to {NODE_MAX} characters"
        )));
    }
    let template = text("vm_template")?;
    if !MacRunner::valid_template(template) {
        return Err(refusal(format!(
            "{field}.vm_template: must be 1 to {} ASCII letters, digits, `.`, `_` or `-`, not start with `-`, and be neither `.` nor `..`",
            MacRunner::TEMPLATE_MAX
        )));
    }
    Ok(Change::Set(Runner {
        node: node.to_owned(),
        vm_template: template.to_owned(),
    }))
}

/// A runner's node exists (`422 validation.failed`) and runs macOS (`422 validation.failed`, `details.node`).
pub(crate) async fn check_node(host: &dyn Host, field: &str, runner: &Runner) -> HostResult<()> {
    let node = host.node(&runner.node).await?.ok_or_else(|| {
        refusal(format!("{field}.node: node {} does not exist", runner.node))
            .with_details(json!({"node": runner.node}))
    })?;
    require_macos(field, &node)
}

fn require_macos(field: &str, node: &orbit_extension::NodeFacts) -> HostResult<()> {
    if node.platform == "macos" {
        return Ok(());
    }
    Err(refusal(format!(
        "{field}.node: node {} runs {}, not macOS",
        node.name, node.platform
    ))
    .with_details(json!({"node": node.name})))
}

/// Checks a runner when it is set. Resolves the Gateway's host, so a caller without one (a database-only path) still
/// stores a checked shape.
pub(crate) async fn check_set(field: &str, runner: &Runner) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    check_node(&*host, field, runner).await
}

/// [`admit`]'s refusal for an offline runner node.
pub(crate) const NODE_UNAVAILABLE: &str = "node.unavailable";

/// What a start checks before it admits the task: the node exists and runs macOS (`422 validation.failed`), the
/// Project names the `default_branch` the VM's checkout branches from (`422 validation.failed`), and, last, the node is
/// online (`503 node.unavailable`).
pub(crate) async fn admit(host: &dyn Host, runner: &Runner, project: i64) -> HostResult<()> {
    let node = host.node(&runner.node).await?.ok_or_else(|| {
        refusal(format!("runner.node: node {} does not exist", runner.node))
            .with_details(json!({"node": runner.node}))
    })?;
    require_macos("runner", &node)?;
    let branch = host
        .project_by_id(project)
        .await?
        .and_then(|p| p.default_branch)
        .filter(|b| !b.is_empty());
    if branch.is_none() {
        return Err(refusal(
            "project: a macOS runner checks out a branch from the Project's default_branch, and the Project has none",
        )
        .with_details(json!({"project": project})));
    }
    // Last: the only refusal here that a wait can fix.
    if !node.online {
        return Err(Refusal::new(
            503,
            NODE_UNAVAILABLE,
            format!("Node {} is offline.", node.name),
        )
        .with_details(json!({"node": node.name})));
    }
    Ok(())
}

/// A task's runner: its own, else its Project's; none runs a Linux Instance.
pub(crate) async fn effective(task: &store::Row) -> HostResult<Option<Runner>> {
    if let Some(runner) = &task.runner {
        return Ok(Some(runner.clone()));
    }
    project(task.project_id).await
}

pub(crate) fn view(runner: Option<&Runner>) -> Value {
    json!(runner)
}

pub(crate) async fn project(project: i64) -> HostResult<Option<Runner>> {
    let Some(row) =
        store::sql("SELECT node, vm_template FROM task_project_runners WHERE project_id = ?1")?
            .bind(project)
            .select_one()
            .await
            .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    Ok(Runner::from_columns(
        row.try_get(0).map_err(crate::database_error)?,
        row.try_get(1).map_err(crate::database_error)?,
    ))
}

pub(crate) async fn set_project(project: i64, value: &Value) -> HostResult<()> {
    match parse(PROJECT_SETTING, value)?.runner() {
        Some(runner) => {
            check_set(PROJECT_SETTING, &runner).await?;
            store::sql(
                "INSERT INTO task_project_runners (project_id, node, vm_template) VALUES (?1, ?2, ?3)
                    ON CONFLICT (project_id) DO UPDATE SET node = excluded.node, vm_template = excluded.vm_template",
            )?
            .bind(project)
            .bind(runner.node)
            .bind(runner.vm_template)
            .statement()
            .await
            .map_err(crate::database_error)?;
        }
        None => {
            store::sql("DELETE FROM task_project_runners WHERE project_id = ?1")?
                .bind(project)
                .statement()
                .await
                .map_err(crate::database_error)?;
        }
    }
    Ok(())
}

/// The `runner` of a `task:create` or `task:update` body, when it names one.
pub(crate) fn field(map: &Map<String, Value>) -> Result<Option<Change>, Refusal> {
    map.get("runner")
        .map(|value| parse("runner", value))
        .transpose()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_runner_names_a_node_and_a_valid_template() {
        let set = parse(
            "runner",
            &json!({"node": "nick", "vm_template": "mac-base"}),
        )
        .unwrap();
        assert_eq!(
            set,
            Change::Set(Runner {
                node: "nick".into(),
                vm_template: "mac-base".into(),
            })
        );
        assert_eq!(parse("runner", &Value::Null).unwrap(), Change::Inherit);
    }

    #[test]
    fn an_invalid_runner_is_a_validation_failure() {
        let long = "a".repeat(65);
        for bad in [
            json!("nick"),
            json!({}),
            json!({"node": "nick"}),
            json!({"node": "", "vm_template": "mac-base"}),
            json!({"node": "nick", "vm_template": ""}),
            json!({"node": "nick", "vm_template": "."}),
            json!({"node": "nick", "vm_template": ".."}),
            json!({"node": "nick", "vm_template": "-foo"}),
            json!({"node": "nick", "vm_template": "--help"}),
            json!({"node": "nick", "vm_template": "a/b"}),
            json!({"node": "nick", "vm_template": "a b"}),
            json!({"node": "nick", "vm_template": long}),
            json!({"node": "nick", "vm_template": "mac-base", "command": "rm"}),
        ] {
            let error = parse("runner", &bad).unwrap_err();
            assert_eq!(
                (error.status, error.code),
                (422, "validation.failed"),
                "{bad}"
            );
        }
    }
}
