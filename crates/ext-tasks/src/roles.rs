//! Role model selections: which provider instance, model and effort a task's implementer and reviewer agents run.
//!
//! - `task:model-set` (`PUT /tasks/{task}/models/{role}`, MCP `task-model-set`) stores a task's override for one role.
//! - The `task_models` Project setting stores a Project's role defaults on the existing Project settings contract.
//! - Hub resolves a role's selection when it builds the next relay request: the task override, else the Project
//!   default, else the Hub default, else the built-in default. That request freezes it in `task_agent_turns`; an earlier turn is never
//!   rewritten.
//!
//! Hub stores the configured key and resolves families only for policy and launch. The Station
//! translates the neutral effort for its driver and refuses a model or effort it does not offer (`tasks.model_refused`,
//! `tasks.effort_refused`), which the task shows as `turn_failed`.

use chrono::Utc;
use orbit_ext_ai_router::{resolve_model_family, task_model_family};
use orbit_extension::{Host, HostResult, Refusal};
use orbit_proto::rpc::{TaskTurnModel, TaskTurnTarget};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    deliverable::Errors,
    store::{sql, ts},
    tasks,
    workflow::Role,
};

/// The Project setting with the role defaults.
pub(crate) const PROJECT_SETTING: &str = "task_models";

const MAX_INSTANCE: usize = 64;
const MAX_MODEL: usize = 255;
const MAX_EFFORT: usize = 64;

/// One role's provider instance, model and optional effort. No effort means the model's own default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
}

/// Where an effective selection came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source {
    Task,
    Project,
    Default,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Project => "project",
            Self::Default => "default",
        }
    }
}

impl Selection {
    /// The built-in role default, used when no selection is stored.
    pub(crate) fn builtin(role: Role) -> Self {
        let effort = match role {
            Role::Implementer => "medium",
            Role::Reviewer => "high",
        };
        Self {
            provider: "claudeAgent".into(),
            model: "claude-opus-5-5".into(),
            effort: Some(effort.into()),
        }
    }

    /// Reads `provider_instance_id`, `model` and `effort` from `map`, adding field errors under `at`.
    fn read(map: &Map<String, Value>, at: &str, errors: &mut Errors) -> Option<Self> {
        let field = |key: &str| {
            if at.is_empty() {
                key.to_owned()
            } else {
                format!("{at}.{key}")
            }
        };
        let provider = errors.required_text(map, at, "provider_instance_id", MAX_INSTANCE);
        if let Some(p) = &provider
            && !instance_id(p)
        {
            errors.add(
                field("provider_instance_id"),
                "must start with a letter or digit and hold only letters, digits, '_', '.' and '-'",
            );
        }
        let model = errors.required_text(map, at, "model", MAX_MODEL);
        if let Some(m) = &model
            && m.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            errors.add(field("model"), "must not hold spaces or control characters");
        }
        if let (Some(provider), Some(model)) = (&provider, &model)
            && let Err(error) = task_model_family(provider, model)
        {
            errors.add(field("model"), error.message);
        }
        let effort = match map.get("effort") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let effort = errors.text(at, "effort", v, MAX_EFFORT);
                if let Some(e) = &effort
                    && (e.is_empty()
                        || !e
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
                {
                    errors.add(
                        field("effort"),
                        "must be a non-empty word of letters, digits, '_', '.' and '-', or null",
                    );
                }
                effort
            }
        };
        Some(Self {
            provider: provider?,
            model: model?,
            effort,
        })
    }

    fn view(&self) -> Value {
        json!({
            "provider_instance_id": self.provider,
            "model": self.model,
            "effort": self.effort,
        })
    }

    /// The relay's driver-neutral model: Hub passes the effort through and never names a provider option.
    pub(crate) fn turn_model(&self) -> TaskTurnModel {
        TaskTurnModel {
            instance_id: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
    }

    fn from_row(row: &laravel::db::Row, at: usize) -> HostResult<Self> {
        use crate::database_error as db;
        Ok(Self {
            provider: row.try_get(at).map_err(db)?,
            model: row.try_get(at + 1).map_err(db)?,
            effort: row.try_get(at + 2).map_err(db)?,
        })
    }
}

/// Resolve only at a binding decision. Explicit IDs never depend on the catalog.
/// Validate stored keys too, since they may predate family support.
pub(crate) async fn concrete_model(
    host: &dyn Host,
    instance: &str,
    model: &str,
) -> HostResult<String> {
    let Some(provider) = task_model_family(instance, model)? else {
        return Ok(model.to_owned());
    };
    resolve_model_family(host, provider, model)
        .await
        .map_err(|_| crate::validation("The AI Router catalog is unavailable. Restore it or choose an explicit model ID."))?
        .ok_or_else(|| crate::validation(format!(
            "The AI Router catalog has no available release for {provider}/{model}. Check the family pin or choose an explicit model ID."
        )))
}

/// A Conn provider instance ID: a letter or digit, then letters, digits, `_`, `.` and `-`.
fn instance_id(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

// ---- Task overrides (`task:model-set`) ----

struct Override {
    selection: Selection,
    revision: i64,
    updated_at: String,
}

async fn task_override(task: i64, role: Role) -> HostResult<Option<Override>> {
    let Some(row) = sql(
        "SELECT provider, model, effort, revision, updated_at FROM task_role_models WHERE task_id = ?1 AND role = ?2",
    )?
    .bind(task)
    .bind(role.as_str())
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    Ok(Some(Override {
        selection: Selection::from_row(&row, 0)?,
        revision: row.try_get(3).map_err(crate::database_error)?,
        updated_at: row.try_get(4).map_err(crate::database_error)?,
    }))
}

async fn project_default(project: i64, role: Role) -> HostResult<Option<Selection>> {
    sql("SELECT provider, model, effort FROM task_project_role_models WHERE project_id = ?1 AND role = ?2")?
        .bind(project)
        .bind(role.as_str())
        .select_one()
        .await
        .map_err(crate::database_error)?
        .map(|row| Selection::from_row(&row, 0))
        .transpose()
}

async fn hub_default(role: Role) -> HostResult<Option<Selection>> {
    sql("SELECT provider, model, effort FROM task_default_role_models WHERE role = ?1")?
        .bind(role.as_str())
        .select_one()
        .await
        .map_err(crate::database_error)?
        .map(|row| Selection::from_row(&row, 0))
        .transpose()
}

// Project and task views deliberately report both inherited defaults as "default".
async fn project_selection(project: i64, role: Role) -> HostResult<(Selection, Source)> {
    if let Some(s) = project_default(project, role).await? {
        return Ok((s, Source::Project));
    }
    Ok((
        hub_default(role)
            .await?
            .unwrap_or_else(|| Selection::builtin(role)),
        Source::Default,
    ))
}

/// Resolve the task override, then Project, Hub and built-in defaults in order.
pub(crate) async fn effective(
    task: i64,
    project: i64,
    role: Role,
) -> HostResult<(Selection, Source)> {
    if let Some(o) = task_override(task, role).await? {
        return Ok((o.selection, Source::Task));
    }
    project_selection(project, role).await
}

/// The models a task's roles run, without repeats, for its start policy.
pub(crate) async fn required_models(
    host: &dyn Host,
    task: i64,
    project: i64,
) -> HostResult<Vec<String>> {
    let pending = crate::workflow::pending_request(task).await?;
    let mut models = Vec::with_capacity(2);
    for role in Role::ALL {
        let model = if let Some((pending_role, agent, request)) = pending
            && role == pending_role
            && let Some((selection, TurnState::Pending | TurnState::Accepted)) =
                turn(agent, request).await?
        {
            selection.model
        } else {
            let (selection, _) = effective(task, project, role).await?;
            concrete_model(host, &selection.provider, &selection.model).await?
        };
        if !models.contains(&model) {
            models.push(model);
        }
    }
    Ok(models)
}

/// The validated body of `task:model-set`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetInput {
    pub(crate) selection: Selection,
    pub(crate) expected_revision: i64,
}

impl SetInput {
    pub(crate) fn parse(body: &Value) -> HostResult<Self> {
        let Value::Object(map) = body else {
            return Err(crate::validation(
                "Send a JSON object with provider_instance_id, model, an optional effort and expected_revision.",
            ));
        };
        let mut errors = Errors::default();
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "provider_instance_id" | "model" | "effort" | "expected_revision"
            ) {
                errors.add(key.clone(), "is not a task:model-set field");
            }
        }
        let selection = Selection::read(map, "", &mut errors);
        let expected_revision = map
            .get("expected_revision")
            .map(|v| v.as_i64().filter(|n| *n >= 0));
        match expected_revision {
            None => errors.add(
                "expected_revision",
                "is required: 0 when the task has no selection for the role yet",
            ),
            Some(None) => errors.add("expected_revision", "must be an integer of at least 0"),
            Some(Some(_)) => {}
        }
        let expected_revision = expected_revision.flatten();
        if !errors.is_empty() {
            return Err(errors.refusal());
        }
        let (Some(selection), Some(expected_revision)) = (selection, expected_revision) else {
            return Err(errors.refusal());
        };
        Ok(Self {
            selection,
            expected_revision,
        })
    }
}

/// Parses the `{role}` path segment.
pub(crate) fn role(segment: &str) -> HostResult<Role> {
    Role::parse(segment).map_err(|_| {
        let mut errors = Errors::default();
        errors.add("role", "must be one of implementer, reviewer");
        errors.refusal()
    })
}

/// `task:model-set`: stores a top-level task's selection for one role, for its next relay request. The caller holds
/// the task lock. An identical selection answers its current record unchanged; any other change needs the current
/// revision, so a stale edit never overwrites a newer one.
///
/// A task whose Instance runs under a fixed allowlist (a requested `allowed_models`, or a guard of unknown origin)
/// refuses a model outside it (`tasks.model_not_allowed`). The guard itself is reconciled with the next relay request.
pub(crate) async fn set(
    host: &dyn Host,
    task: i64,
    role: Role,
    input: SetInput,
) -> HostResult<Value> {
    crate::lifecycle::policy_allows(host, task, &input.selection).await?;
    tasks::transaction(async {
        let (value, _, changed) = save(task, role, input).await?;
        if changed {
            tasks::publish(tasks::UPDATED, task).await?;
            if role == Role::Reviewer {
                // A requested Backlog start held on an unsupported reviewer selection is checked again.
                crate::brief_review::auto::trigger_after_commit(task).await?;
            }
        }
        Ok(value)
    })
    .await
}

/// Stores the selection in the caller's transaction. Returns its record, the task's Project and whether it changed.
pub(crate) async fn save(task: i64, role: Role, input: SetInput) -> HostResult<(Value, i64, bool)> {
    {
        let row = tasks::find(task).await?;
        if row.parent_id.is_some() {
            return Err(Refusal::conflict(
                "tasks.subtask_lifecycle",
                "Role models belong to the top-level task.",
            ));
        }
        if tasks::status_of(&row)?.ended() {
            return Err(Refusal::conflict(
                "tasks.ended",
                "The task has ended; its role models no longer change.",
            ));
        }
        let current = task_override(task, role).await?;
        if let Some(current) = &current
            && current.selection == input.selection
        {
            return Ok((view(task, role, current), row.project_id, false));
        }
        let revision = current.as_ref().map_or(0, |c| c.revision);
        if input.expected_revision != revision {
            return Err(Refusal::conflict(
                "tasks.model_revision_conflict",
                format!(
                    "The {} selection changed since revision {}; read it and send expected_revision {revision}.",
                    role.as_str(),
                    input.expected_revision
                ),
            )
            .with_details(json!({"current_revision": revision})));
        }
        let now = ts(Utc::now());
        let s = &input.selection;
        sql("INSERT INTO task_role_models (task_id, role, provider, model, effort, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?6)
             ON CONFLICT (task_id, role) DO UPDATE SET provider = excluded.provider, model = excluded.model,
                effort = excluded.effort, revision = task_role_models.revision + 1, updated_at = excluded.updated_at")?
            .bind(task)
            .bind(role.as_str())
            .bind(&s.provider)
            .bind(&s.model)
            .bind(s.effort.as_deref())
            .bind(&now)
            .statement()
            .await
            .map_err(crate::database_error)?;
        let stored = task_override(task, role)
            .await?
            .ok_or_else(|| crate::workflow::store::invalid_record("missing task role model"))?;
        Ok((view(task, role, &stored), row.project_id, true))
    }
}

fn view(task: i64, role: Role, o: &Override) -> Value {
    let mut value = o.selection.view();
    let map = value.as_object_mut().expect("selection view is an object");
    map.insert("task_id".into(), json!(task));
    map.insert("role".into(), json!(role.as_str()));
    map.insert("source".into(), json!(Source::Task.as_str()));
    map.insert("revision".into(), json!(o.revision));
    map.insert("updated_at".into(), json!(o.updated_at));
    value
}

// ---- Hub and Project defaults ----

pub(crate) async fn project_view(project: i64) -> HostResult<Value> {
    let mut out = Map::new();
    for role in Role::ALL {
        let (selection, source) = project_selection(project, role).await?;
        let mut value = selection.view();
        value["source"] = json!(source.as_str());
        out.insert(role.as_str().into(), value);
    }
    Ok(Value::Object(out))
}

pub(crate) async fn hub_view() -> HostResult<Value> {
    let mut out = Map::new();
    for role in Role::ALL {
        let (selection, source) = match hub_default(role).await? {
            Some(s) => (s, "hub"),
            None => (Selection::builtin(role), "default"),
        };
        let mut value = selection.view();
        value["source"] = json!(source);
        out.insert(role.as_str().into(), value);
    }
    Ok(Value::Object(out))
}

fn role_changes(
    map: &Map<String, Value>,
    prefix: &str,
) -> HostResult<Vec<(Role, Option<Selection>)>> {
    let mut errors = Errors::default();
    let mut changes = Vec::new();
    for (key, v) in map {
        let path = format!("{prefix}{key}");
        let Ok(role) = Role::parse(key) else {
            errors.add(path, "is not a task role: use implementer or reviewer");
            continue;
        };
        match v {
            Value::Null => changes.push((role, None)),
            Value::Object(fields) => {
                for field in fields.keys() {
                    if !matches!(field.as_str(), "provider_instance_id" | "model" | "effort") {
                        errors.add(format!("{path}.{field}"), "is not a role model field");
                    }
                }
                if let Some(s) = Selection::read(fields, &path, &mut errors) {
                    changes.push((role, Some(s)));
                }
            }
            _ => errors.add(
                path,
                "must be an object with provider_instance_id, model and an optional effort, or null",
            ),
        }
    }

    if !errors.is_empty() {
        return Err(errors.refusal());
    }
    Ok(changes)
}

/// Apply a validated patch in the caller's transaction and report a stored reviewer change.
pub(crate) async fn set_hub(value: &Value) -> HostResult<bool> {
    let map = value
        .as_object()
        .ok_or_else(|| crate::validation("Send an object keyed by task role."))?;
    let mut reviewer_changed = false;
    let now = ts(Utc::now());
    for (role, selection) in role_changes(map, "")? {
        if hub_default(role).await? == selection {
            continue;
        }
        if let Some(s) = selection {
            sql("INSERT INTO task_default_role_models (role, provider, model, effort, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (role) DO UPDATE SET provider = excluded.provider,
                    model = excluded.model, effort = excluded.effort, updated_at = excluded.updated_at")?
                .bind(role.as_str())
                .bind(&s.provider)
                .bind(&s.model)
                .bind(s.effort.as_deref())
                .bind(&now)
                .statement()
                .await
                .map_err(crate::database_error)?;
        } else {
            sql("DELETE FROM task_default_role_models WHERE role = ?1")?
                .bind(role.as_str())
                .statement()
                .await
                .map_err(crate::database_error)?;
        }
        reviewer_changed |= role == Role::Reviewer;
    }
    Ok(reviewer_changed)
}

/// Clearing one or both Project overrides restores inheritance from the Hub.
pub(crate) async fn set_project(project: i64, value: &Value) -> HostResult<()> {
    let changes = match value {
        Value::Null => Role::ALL.iter().map(|r| (*r, None)).collect(),
        Value::Object(map) => role_changes(map, &format!("{PROJECT_SETTING}."))?,
        _ => {
            let mut errors = Errors::default();
            errors.add(PROJECT_SETTING, "must be an object keyed by role, or null");
            return Err(errors.refusal());
        }
    };
    let now = ts(Utc::now());
    for (role, selection) in changes {
        match selection {
            None => {
                sql("DELETE FROM task_project_role_models WHERE project_id = ?1 AND role = ?2")?
                    .bind(project)
                    .bind(role.as_str())
                    .statement()
                    .await
                    .map_err(crate::database_error)?;
            }
            Some(s) => {
                sql("INSERT INTO task_project_role_models (project_id, role, provider, model, effort, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT (project_id, role) DO UPDATE SET provider = excluded.provider,
                        model = excluded.model, effort = excluded.effort, updated_at = excluded.updated_at")?
                    .bind(project)
                    .bind(role.as_str())
                    .bind(&s.provider)
                    .bind(&s.model)
                    .bind(s.effort.as_deref())
                    .bind(&now)
                    .statement()
                    .await
                    .map_err(crate::database_error)?;
            }
        }
    }
    Ok(())
}

// ---- The freeze point: one relay request's selection ----

/// What became of a relay request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnState {
    /// Sent; the Station's answer is not known (no reply yet, a lost acknowledgement or a transport failure).
    Pending,
    /// The Station accepted it.
    Accepted,
    /// The Station positively refused its model or effort, or the task Instance's guard did; a new choice may
    /// correct it.
    Refused,
}

impl TurnState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Refused => "refused",
        }
    }

    fn parse(word: &str) -> HostResult<Self> {
        match word {
            "pending" => Ok(Self::Pending),
            "accepted" => Ok(Self::Accepted),
            "refused" => Ok(Self::Refused),
            _ => Err(crate::workflow::store::invalid_record(
                "unknown task turn state",
            )),
        }
    }
}

/// A single dispatch decision shared by the guard and relay.
#[derive(Debug)]
pub(crate) struct Frozen {
    pub(crate) target: TaskTurnTarget,
    pub(crate) selection: Selection,
    pub(crate) replay: bool,
}

/// The selection a relay request froze, and the target that carries it.
///
/// - The first request records the role's effective selection. From then on the request is frozen: a replay of a
///   pending request (its answer was lost) or an accepted one sends exactly that selection again, whatever changed
///   since. Only a request that was positively refused takes the role's current selection, so a new choice corrects
///   it.
/// - An agent without a conversation launches with the selection (and its launch selection follows, since no turn
///   ran on it). An agent with a conversation gets `Configure` when the selection differs from the last one known to
///   be configured on its thread (its latest accepted turn's, else its launch selection), else `Existing`. A pending
///   or refused request never counts as a switch.
/// - A `Configure` with no accepted turn since leaves the thread's selection unknown: the Conn Server may have saved
///   it and then refused the send. Until a turn is accepted, every new or corrected request configures the thread
///   again, so switching X -> Y -> X before an accepted turn still reconfigures X. A replay of an accepted request
///   stays the identical request.
/// - Every record belongs to its agent: another task's request with the same ID is a different request.
pub(crate) async fn freeze(
    host: &dyn Host,
    task: i64,
    project: i64,
    agent: &crate::workflow::Agent,
    title: String,
    request_id: Uuid,
) -> HostResult<Frozen> {
    // The task lock serializes dispatches. Keep the catalog read outside the
    // write transaction, and never consult it for an already admitted request.
    let saved = turn(agent.id, request_id).await?;
    let state = saved.as_ref().map(|(_, state)| *state);
    let selection = match saved {
        Some((selection, TurnState::Pending | TurnState::Accepted)) => selection,
        None | Some((_, TurnState::Refused)) => {
            let (mut selection, _) = effective(task, project, agent.role()).await?;
            selection.model = concrete_model(host, &selection.provider, &selection.model).await?;
            selection
        }
    };
    tasks::transaction(async {
        let replay = matches!(state, Some(TurnState::Pending | TurnState::Accepted));
        if !replay {
            sql("INSERT INTO task_agent_turns (agent_id, request_id, provider, model, effort, state, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)
                 ON CONFLICT (agent_id, request_id) DO UPDATE SET provider = excluded.provider,
                    model = excluded.model, effort = excluded.effort, state = 'pending'
                 WHERE state = 'refused' RETURNING id")?
            .bind(agent.id)
            .bind(request_id.to_string())
            .bind(&selection.provider)
            .bind(&selection.model)
            .bind(selection.effort.as_deref())
            .bind(ts(Utc::now()))
            .select_one()
            .await
            .map_err(crate::database_error)?
            .ok_or_else(|| crate::workflow::store::invalid_record("task turn already frozen"))?;
        }
        let target = target(agent, title, request_id, &selection, state).await?;
        Ok(Frozen { target, selection, replay })
    }).await
}

async fn target(
    agent: &crate::workflow::Agent,
    title: String,
    request_id: Uuid,
    selection: &Selection,
    state: Option<TurnState>,
) -> HostResult<TaskTurnTarget> {
    let Some(thread_id) = agent.conversation_id.clone() else {
        crate::workflow::store::relaunch_selection(agent.id, selection).await?;
        return Ok(TaskTurnTarget::New {
            title: format!("{} · {title}", agent.role().label()),
            model: selection.turn_model(),
        });
    };
    let running = match last_accepted(agent.id, request_id).await? {
        Some(s) => s,
        None => agent.launch_selection(),
    };
    let unknown = state != Some(TurnState::Accepted) && configure_unsettled(agent.id).await?;
    let target = if &running == selection && !unknown {
        TaskTurnTarget::Existing { thread_id }
    } else {
        sql("UPDATE task_agents SET configure_unsettled = 1 WHERE id = ?1")?
            .bind(agent.id)
            .statement()
            .await
            .map_err(crate::database_error)?;
        TaskTurnTarget::Configure {
            thread_id,
            model: selection.turn_model(),
        }
    };
    Ok(target)
}

/// Whether a `Configure` went out on `agent`'s thread with no accepted turn since, leaving its selection unknown.
async fn configure_unsettled(agent: i64) -> HostResult<bool> {
    Ok(
        sql("SELECT configure_unsettled FROM task_agents WHERE id = ?1")?
            .bind(agent)
            .scalar::<i64>()
            .await
            .map_err(crate::database_error)?
            .unwrap_or(0)
            != 0,
    )
}

/// Whether `agent` already has at least one accepted relay turn recorded in `task_agent_turns`.
pub(crate) async fn has_accepted_turn(agent: i64) -> HostResult<bool> {
    Ok(sql(
        "SELECT EXISTS(SELECT 1 FROM task_agent_turns WHERE agent_id = ?1 AND state = 'accepted')",
    )?
    .bind(agent)
    .scalar::<i64>()
    .await
    .map_err(crate::database_error)?
    .unwrap_or(0)
        != 0)
}

/// Records what became of an agent's relay request. An accepted request stays accepted. A newly accepted request
/// ran on the selection it froze, so the thread's selection is known again.
pub(crate) async fn settle(agent: i64, request_id: Uuid, state: TurnState) -> HostResult<()> {
    if state == TurnState::Accepted {
        sql("UPDATE task_agents SET configure_unsettled = 0 WHERE id = ?1 AND EXISTS (
                 SELECT 1 FROM task_agent_turns WHERE agent_id = ?1 AND request_id = ?2 AND state <> 'accepted')")?
        .bind(agent)
        .bind(request_id.to_string())
        .statement()
        .await
        .map_err(crate::database_error)?;
    }
    sql("UPDATE task_agent_turns SET state = ?3 WHERE agent_id = ?1 AND request_id = ?2 AND state <> 'accepted'")?
        .bind(agent)
        .bind(request_id.to_string())
        .bind(state.as_str())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

async fn turn(agent: i64, request_id: Uuid) -> HostResult<Option<(Selection, TurnState)>> {
    sql("SELECT provider, model, effort, state FROM task_agent_turns WHERE agent_id = ?1 AND request_id = ?2")?
        .bind(agent)
        .bind(request_id.to_string())
        .select_one()
        .await
        .map_err(crate::database_error)?
        .map(|row| {
            Ok((
                Selection::from_row(&row, 0)?,
                TurnState::parse(&row.try_get::<String>(3).map_err(crate::database_error)?)?,
            ))
        })
        .transpose()
}

async fn last_accepted(agent: i64, except: Uuid) -> HostResult<Option<Selection>> {
    sql("SELECT provider, model, effort FROM task_agent_turns
         WHERE agent_id = ?1 AND state = 'accepted' AND request_id <> ?2 ORDER BY id DESC LIMIT 1")?
    .bind(agent)
    .bind(except.to_string())
    .select_one()
    .await
    .map_err(crate::database_error)?
    .map(|row| Selection::from_row(&row, 0))
    .transpose()
}

/// Each relay request's frozen selection for an agent, oldest first, as `task:agent:list` shows it.
pub(crate) async fn turns(agent: i64) -> HostResult<Vec<Value>> {
    sql("SELECT provider, model, effort, state, created_at FROM task_agent_turns WHERE agent_id = ?1 ORDER BY id")?
        .bind(agent)
        .select()
        .await
        .map_err(crate::database_error)?
        .iter()
        .map(|row| {
            let mut value = Selection::from_row(row, 0)?.view();
            let map = value.as_object_mut().expect("selection view is an object");
            map.insert(
                "state".into(),
                json!(row.try_get::<String>(3).map_err(crate::database_error)?),
            );
            map.insert(
                "created_at".into(),
                json!(row.try_get::<String>(4).map_err(crate::database_error)?),
            );
            Ok(value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: &Value) -> HostResult<SetInput> {
        SetInput::parse(body)
    }

    #[test]
    fn a_selection_keeps_tiered_ids_verbatim_and_effort_optional() {
        let input = parse(&json!({
            "provider_instance_id": "codex-work",
            "model": "claude-opus-5-5[1m]",
            "expected_revision": 0,
        }))
        .unwrap();
        assert_eq!(input.selection.provider, "codex-work");
        assert_eq!(input.selection.model, "claude-opus-5-5[1m]");
        assert_eq!(input.selection.effort, None);
        let input = parse(&json!({
            "provider_instance_id": "antigravity",
            "model": "gemini-3-pro-high",
            "effort": "xhigh",
            "expected_revision": 3,
        }))
        .unwrap();
        assert_eq!(input.selection.effort.as_deref(), Some("xhigh"));
        assert_eq!(input.expected_revision, 3);
        assert_eq!(
            input.selection.turn_model(),
            TaskTurnModel {
                instance_id: "antigravity".into(),
                model: "gemini-3-pro-high".into(),
                effort: Some("xhigh".into()),
            }
        );
    }

    #[test]
    fn a_malformed_selection_is_refused_by_field() {
        let refused = parse(&json!({
            "provider_instance_id": "-bad id",
            "model": "two words",
            "effort": "",
            "driver": "codex",
        }))
        .unwrap_err();
        assert_eq!(refused.code, "validation_failed");
        let fields = refused.details.unwrap()["fields"].clone();
        for field in [
            "provider_instance_id",
            "model",
            "effort",
            "driver",
            "expected_revision",
        ] {
            assert!(fields[field].is_array(), "{field}: {fields}");
        }
        assert_eq!(parse(&json!("x")).unwrap_err().code, "validation_failed");
        assert_eq!(role("planner").unwrap_err().code, "validation_failed");
        assert_eq!(role("reviewer").unwrap(), Role::Reviewer);
    }

    #[test]
    fn the_builtin_defaults_are_the_former_fixed_profile() {
        assert_eq!(
            Selection::builtin(Role::Implementer).view(),
            json!({"provider_instance_id": "claudeAgent", "model": "claude-opus-5-5", "effort": "medium"})
        );
        assert_eq!(
            Selection::builtin(Role::Reviewer).view(),
            json!({"provider_instance_id": "claudeAgent", "model": "claude-opus-5-5", "effort": "high"})
        );
    }
}
