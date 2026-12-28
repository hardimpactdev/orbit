//! A macOS runner requires a `VMPal` template. An optional node hint also admits legacy Macs.
//! Tasks can override their Project runner subject to the Project's execution policy.

use orbit_extension::{Host, HostResult, MacRunner, NodeFacts, ProjectFacts, Refusal};
use orbit_proto::instance::VmTemplate;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{model::Execution, store};

pub(crate) const EXECUTION: &str = "task_execution";
pub(crate) const PROJECT_SETTING: &str = "task_runner";
/// The longest node name a runner names; a node's name is its agent's NATS identity.
const NODE_MAX: usize = 63;

/// The macOS node and `VMPal` template of a runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Runner {
    #[serde(rename = "node")]
    pub hint_node: Option<String>,
    /// Who the hinted node is, once [`check_node`] found it. A hint stays that node's when it is renamed, and is no
    /// other node's that takes its name.
    #[serde(skip)]
    pub hint_id: Option<String>,
    pub vm_template: String,
}

impl Runner {
    /// The hint by its identity and its name, as the queries over `node_names` answer them.
    pub(crate) fn from_columns(
        id: Option<String>,
        node: Option<String>,
        template: Option<String>,
    ) -> Option<Self> {
        Some(Self {
            hint_node: node,
            hint_id: id,
            vm_template: template?,
        })
    }

    /// The runner as the Hub core takes it.
    pub(crate) fn target(&self, node: String) -> MacRunner {
        MacRunner {
            node,
            vm_template: VmTemplate {
                name: self.vm_template.clone(),
                provider_clis: None,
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

/// Reads a runner value: null, or `vm_template` and optional `node`. Checks the template's shape but not the node, which
/// [`check_node`] looks up.
pub(crate) fn parse(field: &str, value: &Value) -> Result<Change, Refusal> {
    if value.is_null() {
        return Ok(Change::Inherit);
    }
    let Some(map) = value.as_object() else {
        return Err(refusal(format!(
            "{field}: must be an object with vm_template and optional node, or null"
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
    let node = match map.get("node") {
        None | Some(Value::Null) => None,
        _ => Some(text("node")?),
    };
    if node.is_some_and(|node| {
        node.is_empty() || node.len() > NODE_MAX || node.chars().any(char::is_control)
    }) {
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
        hint_node: node.map(str::to_owned),
        hint_id: None,
        vm_template: template.to_owned(),
    }))
}

/// A runner's node exists (`422 validation.failed`) and runs macOS (`422 validation.failed`, `details.node`). A new hint
/// is that node's from here on, and a recorded one names no other.
pub(crate) async fn check_node(
    host: &dyn Host,
    field: &str,
    runner: &mut Runner,
) -> HostResult<()> {
    let Some(name) = &runner.hint_node else {
        return Ok(());
    };
    let node = host
        .node(name)
        .await?
        .filter(|node| runner.hint_id.is_none() || runner.hints(node))
        .ok_or_else(|| {
            refusal(format!("{field}.node: node {name} does not exist"))
                .with_details(json!({"node": name}))
        })?;
    require_macos(field, &node)?;
    runner.hint_id = Some(node.id);
    Ok(())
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

/// Checks a runner when it is set. Resolves the Hub's host, so a caller without one (a database-only path) still
/// stores a checked shape.
pub(crate) async fn check_set(field: &str, runner: &mut Runner) -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(crate::database_error)?;
    check_node(&*host, field, runner).await
}

/// [`admit`]'s refusal for an offline runner node.
pub(crate) const NODE_UNAVAILABLE: &str = "node.unavailable";

impl Runner {
    /// Whether the hint names `node`.
    pub(crate) fn hints(&self, node: &NodeFacts) -> bool {
        self.hint_id.as_ref() == Some(&node.id)
    }

    /// Whether a new task VM can start on `node` now: it serves the template, and a refresh verified the template with
    /// the approved provider CLIs.
    pub(crate) fn accepts(&self, node: &NodeFacts) -> bool {
        self.serves(node)
            && node
                .ready_templates
                .as_ref()
                .is_none_or(|ready| ready.contains(&self.vm_template))
    }

    /// What a start with no slot waits for.
    pub(crate) fn waits_for(&self, nodes: &[NodeFacts]) -> String {
        let template = &self.vm_template;
        let serving = || nodes.iter().filter(|node| self.serves(node));
        if serving().any(|node| self.accepts(node)) {
            return format!("Waiting for a free Mac slot with template {template}");
        }
        let running = nodes.iter().any(|node| self.has_running_template(node));
        // A hinted Mac that lists no template serves without holding a copy to refresh, so a running copy elsewhere
        // says more.
        if serving().any(|node| !running || node.vm_templates.contains(template)) {
            return format!(
                "Waiting for a refresh to give template {template} the approved provider CLIs"
            );
        }
        if running {
            return format!(
                "Template {template} is currently running and must be stopped before tasks can clone from it or refresh it"
            );
        }
        format!("Waiting for a free Mac slot with template {template}")
    }

    /// The wait recorded for a start at `position` in the shared Mac FIFO.
    pub(crate) fn queued_wait(&self, nodes: &[NodeFacts], position: i64) -> String {
        format!("{} (place {position}).", self.waits_for(nodes))
    }

    /// Whether `node` is an eligible Mac that currently holds this runner's template in a running
    /// (non-stopped) state.
    fn has_running_template(&self, node: &NodeFacts) -> bool {
        node.online
            && node.platform == "macos"
            && node.max_concurrent_vms > 0
            && (node.task_instances == Some(true) || self.hints(node))
            && node.running_vm_templates.contains(&self.vm_template)
    }

    fn serves(&self, node: &NodeFacts) -> bool {
        if node.running_vm_templates.contains(&self.vm_template) {
            return false;
        }
        let advertised = node.vm_templates.contains(&self.vm_template);
        node.online
            && node.platform == "macos"
            && node.max_concurrent_vms > 0
            && ((node.task_instances == Some(true) && advertised)
                || (self.hints(node)
                    && (advertised
                        || (node.vm_templates.is_empty() && node.running_vm_templates.is_empty()))))
    }
}

/// The Mac pool, once it or the runner's own node admits `runner` for Project `project`.
pub(crate) async fn admit(
    host: &dyn Host,
    runner: &Runner,
    project: i64,
) -> HostResult<Vec<NodeFacts>> {
    let pool = host.mac_task_nodes().await?;
    let hint = match &runner.hint_node {
        Some(name) if !pool.iter().any(|node| runner.accepts(node)) => {
            host.node(name).await?.filter(|node| runner.hints(node))
        }
        _ => None,
    };
    let facts = host.project_by_id(project).await?;
    judge(runner, project, &pool, hint.as_ref(), facts.as_ref())?;
    Ok(pool)
}

/// Keep legacy validation when no pool member can serve the template. `pool` may hold other nodes, which
/// accept no runner; `hint` is the node the runner names.
pub(crate) fn judge(
    runner: &Runner,
    project: i64,
    pool: &[NodeFacts],
    hint: Option<&NodeFacts>,
    facts: Option<&ProjectFacts>,
) -> HostResult<()> {
    let legacy = if let Some(name) = &runner.hint_node
        && !pool.iter().any(|node| runner.accepts(node))
    {
        let node = hint.ok_or_else(|| {
            refusal(format!("runner.node: node {name} does not exist"))
                .with_details(json!({"node":name}))
        })?;
        require_macos("runner", node)?;
        Some(node)
    } else {
        None
    };
    if facts
        .and_then(|p| p.default_branch.as_deref())
        .is_none_or(str::is_empty)
    {
        return Err(refusal(
            "project: a macOS runner checks out a branch from the Project's default_branch, and the Project has none",
        )
        .with_details(json!({"project": project})));
    }
    // Last: the only refusal here that a wait can fix.
    if let Some(node) = legacy
        && !node.online
        && node.task_instances != Some(true)
    {
        return Err(Refusal::new(
            503,
            NODE_UNAVAILABLE,
            format!("Node {} is offline.", node.name),
        )
        .with_details(json!({"node": node.name})));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Project {
    pub execution: Option<Execution>,
    pub runner: Option<Runner>,
}

impl Project {
    pub(crate) fn resolve(&self, own: Option<&Runner>) -> HostResult<Option<Runner>> {
        match self.execution {
            Some(Execution::WebLab) if own.is_some() => Err(refusal(
                "runner: a web_lab Project cannot use a task macOS runner",
            )),
            Some(Execution::WebLab) => Ok(None),
            Some(Execution::MacRunner) if self.runner.is_none() => Err(refusal(
                "task_execution: mac_runner requires a Project task_runner",
            )),
            _ => Ok(own.or(self.runner.as_ref()).cloned()),
        }
    }
}

pub(crate) async fn effective(task: &store::Row) -> HostResult<Option<Runner>> {
    project(task.project_id)
        .await?
        .resolve(task.runner.as_ref())
}

pub(crate) async fn check_override(project_id: i64, runner: &mut Runner) -> HostResult<()> {
    project(project_id).await?.resolve(Some(runner))?;
    check_set("runner", runner).await
}

pub(crate) fn view(runner: Option<&Runner>) -> Value {
    json!(runner)
}

pub(crate) async fn project(project: i64) -> HostResult<Project> {
    let row = store::sql(
        "SELECT e.execution, r.node, COALESCE((SELECT name FROM node_names WHERE id = r.node), r.node), r.vm_template FROM (SELECT ?1 AS project_id) p
         LEFT JOIN task_project_execution e USING (project_id)
         LEFT JOIN task_project_runners r USING (project_id)",
    )?
    .bind(project)
    .select_one()
    .await
    .map_err(crate::database_error)?
    .ok_or_else(|| crate::database_error(laravel::Error::msg("missing task placement")))?;
    let execution: Option<String> = row.try_get(0).map_err(crate::database_error)?;
    Ok(Project {
        execution: execution
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|e: String| crate::database_error(laravel::Error::msg(e)))?,
        runner: Runner::from_columns(
            row.try_get(1).map_err(crate::database_error)?,
            row.try_get(2).map_err(crate::database_error)?,
            row.try_get(3).map_err(crate::database_error)?,
        ),
    })
}

/// Validate the resulting pair before writing either field in project:update's transaction.
pub(crate) async fn set_project(id: i64, changes: &Map<String, Value>) -> HostResult<()> {
    let declaration = changes.get(EXECUTION);
    let setting = changes.get(PROJECT_SETTING);
    if declaration.is_none() && setting.is_none() {
        return Ok(());
    }
    let mut next = project(id).await?;
    if let Some(value) = declaration {
        next.execution =
            match value {
                Value::Null => None,
                _ => Some(value.as_str().and_then(|s| s.parse().ok()).ok_or_else(|| {
                    refusal("task_execution: must be web_lab, mac_runner or null")
                })?),
            };
    }
    if let Some(value) = setting {
        next.runner = parse(PROJECT_SETTING, value)?.runner();
        if next.execution == Some(Execution::WebLab) && next.runner.is_some() {
            return Err(refusal("task_runner: cannot be set for web_lab"));
        }
    }
    next.resolve(None)?;
    if next.execution != Some(Execution::WebLab)
        && let Some(runner) = &mut next.runner
    {
        check_set(PROJECT_SETTING, runner).await?;
    }
    if declaration.is_some() {
        if let Some(execution) = next.execution {
            store::sql(
                "INSERT INTO task_project_execution (project_id, execution) VALUES (?1, ?2)
                 ON CONFLICT (project_id) DO UPDATE SET execution = excluded.execution",
            )?
            .bind(id)
            .bind(execution.as_str())
            .statement()
            .await
            .map_err(crate::database_error)?;
        } else {
            store::sql("DELETE FROM task_project_execution WHERE project_id = ?1")?
                .bind(id)
                .statement()
                .await
                .map_err(crate::database_error)?;
        }
    }
    if setting.is_none() {
        return Ok(());
    }
    match next.runner {
        Some(runner) => {
            store::sql(
                "INSERT INTO task_project_runners (project_id, node, vm_template) VALUES (?1, ?2, ?3)
                    ON CONFLICT (project_id) DO UPDATE SET node = excluded.node, vm_template = excluded.vm_template",
            )?
            .bind(id)
            .bind(runner.hint_id)
            .bind(runner.vm_template)
            .statement()
            .await
            .map_err(crate::database_error)?;
        }
        None => {
            store::sql("DELETE FROM task_project_runners WHERE project_id = ?1")?
                .bind(id)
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
    use orbit_extension::testing::node_id;
    use serde_json::json;

    use super::*;

    #[test]
    fn execution_constrains_inheritance_and_task_overrides() {
        let mac = Runner {
            hint_node: Some("nick".into()),
            hint_id: Some(node_id("nick")),
            vm_template: "base".into(),
        };
        let mut project = Project {
            execution: None,
            runner: None,
        };
        assert_eq!(project.resolve(None).unwrap(), None);
        assert_eq!(project.resolve(Some(&mac)).unwrap().as_ref(), Some(&mac));
        project.execution = Some(Execution::MacRunner);
        assert!(project.resolve(None).is_err());
        assert!(project.resolve(Some(&mac)).is_err());
        project.runner = Some(mac.clone());
        assert_eq!(project.resolve(None).unwrap().as_ref(), Some(&mac));
        project.execution = Some(Execution::WebLab);
        assert_eq!(project.resolve(None).unwrap(), None);
        assert!(project.resolve(Some(&mac)).is_err());
        project.execution = None;
        assert_eq!(project.resolve(None).unwrap(), Some(mac));
    }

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
                hint_node: Some("nick".into()),
                hint_id: None,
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

    fn mac_facts(name: &str) -> NodeFacts {
        NodeFacts {
            id: node_id(name),
            name: name.into(),
            platform: "macos".into(),
            online: true,
            private_address: None,
            wireguard_peer: false,
            wireguard_address: None,
            serves_routes: false,
            roles: Vec::new(),
            vm_templates: Vec::new(),
            running_vm_templates: Vec::new(),
            ready_templates: None,
            task_priority: 0,
            task_vm_count: 0,
            max_concurrent_vms: 2,
            task_instances: Some(true),
            task_slots: None,
        }
    }

    #[test]
    fn waits_for_distinguishes_running_template_from_refresh_and_missing() {
        let pooled = Runner {
            hint_node: None,
            hint_id: None,
            vm_template: "studio-vm".into(),
        };
        let hinted = Runner {
            hint_node: Some("studio".into()),
            hint_id: Some(node_id("studio")),
            vm_template: "studio-vm".into(),
        };

        // Template VM is left running on the only Mac (so stopped vm_templates is empty and
        // ready_templates is empty): must NOT be accepted and must report it is running, not
        // missing approved provider CLIs.
        let running = NodeFacts {
            running_vm_templates: vec!["studio-vm".into()],
            ready_templates: Some(Vec::new()),
            ..mac_facts("studio")
        };
        assert!(!pooled.accepts(&running));
        assert!(!hinted.accepts(&running));
        assert_eq!(
            pooled.waits_for(std::slice::from_ref(&running)),
            "Template studio-vm is currently running and must be stopped before tasks can clone from it or refresh it"
        );
        assert_eq!(
            hinted.waits_for(std::slice::from_ref(&running)),
            "Template studio-vm is currently running and must be stopped before tasks can clone from it or refresh it"
        );

        // Even before a rollout (ready_templates == None), a running template on a hinted node
        // must not be treated as clone-ready.
        let running_no_rollout = NodeFacts {
            running_vm_templates: vec!["studio-vm".into()],
            ready_templates: None,
            task_instances: None,
            ..mac_facts("studio")
        };
        assert!(!hinted.accepts(&running_no_rollout));
        assert_eq!(
            hinted.waits_for(&[running_no_rollout]),
            "Template studio-vm is currently running and must be stopped before tasks can clone from it or refresh it"
        );

        // Stopped template needing refresh still reports the provider CLI refresh wait message.
        let unverified = NodeFacts {
            vm_templates: vec!["studio-vm".into()],
            ready_templates: Some(Vec::new()),
            ..mac_facts("studio")
        };
        assert!(!pooled.accepts(&unverified));
        assert_eq!(
            pooled.waits_for(std::slice::from_ref(&unverified)),
            "Waiting for a refresh to give template studio-vm the approved provider CLIs"
        );

        // Missing template (neither stopped nor running) waits for a free slot.
        let missing = NodeFacts {
            vm_templates: vec!["other-vm".into()],
            ready_templates: Some(vec!["other-vm".into()]),
            ..mac_facts("studio")
        };
        assert_eq!(
            pooled.waits_for(&[missing]),
            "Waiting for a free Mac slot with template studio-vm"
        );

        // If another Mac has a stopped, ready copy of the template, slot wait wins over a running copy.
        let ready = NodeFacts {
            vm_templates: vec!["studio-vm".into()],
            ready_templates: Some(vec!["studio-vm".into()]),
            ..mac_facts("mini")
        };
        assert!(pooled.accepts(&ready));
        assert_eq!(
            pooled.waits_for(&[running.clone(), ready]),
            "Waiting for a free Mac slot with template studio-vm"
        );

        // If another Mac has a stopped copy waiting for refresh, refresh wait wins over a running copy.
        assert_eq!(
            pooled.waits_for(&[running.clone(), unverified]),
            "Waiting for a refresh to give template studio-vm the approved provider CLIs"
        );

        // A hinted Mac that lists no template holds no copy to refresh: the running copy elsewhere wins.
        let empty = NodeFacts {
            ready_templates: Some(Vec::new()),
            ..mac_facts("mini")
        };
        let hinted_empty = Runner {
            hint_node: Some("mini".into()),
            hint_id: Some(node_id("mini")),
            vm_template: "studio-vm".into(),
        };
        assert_eq!(
            hinted_empty.waits_for(&[running, empty]),
            "Template studio-vm is currently running and must be stopped before tasks can clone from it or refresh it"
        );
    }
}
