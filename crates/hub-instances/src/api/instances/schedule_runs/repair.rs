//! `schedule-run:repair` (`POST /schedule-runs/{run}/repair`): hands the prepared Instance of a run whose change fails the
//! Project's checks to one automated task that repairs it.
//!
//! The task, its binding to the Instance, its first turn and the run's `task_id` are one transaction, whose last step is
//! the conditional update that takes the run ([`wdb::hand_off`]). A publication, a completion and the deadline take the run
//! by the same condition, so one of them wins, and a repair that lost leaves no task and touches no Instance.

use super::*;
use orbit_extension::task_groups::{PreparedInstance, ReadyTaskGroup};

mod brief;

/// The extension that a repair needs.
const TASKS: &str = "tasks";
/// The most bytes of `sanitized_summary` and `package_summary`. The brief keeps less of them.
const SUMMARY_MAX: usize = 64 * 1024;
const EVIDENCE_MAX: usize = 256 * 1024;
const COMMAND_MAX: usize = 8 * 1024;
const FILES_MAX: usize = 10_000;
const PATH_MAX: usize = 4096;
const ECOSYSTEMS_MAX: usize = 16;
const ECOSYSTEM_MAX: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::api::instances) struct RepairBody {
    head_commit: Option<Value>,
    changed_files: Option<Value>,
    ecosystems: Option<Value>,
    package_summary: Option<Value>,
    patch_sha256: Option<Value>,
    patch_bytes: Option<Value>,
    failed_command: Option<Value>,
    exit_code: Option<Value>,
    sanitized_summary: Option<Value>,
    evidence_excerpt: Option<Value>,
    evidence_truncated: Option<Value>,
}

/// How the change of a run failed, as the caller sent it: nothing here is redacted yet.
#[derive(Debug, Clone)]
struct Failure {
    head: Commit,
    changed_files: Vec<String>,
    ecosystems: Vec<String>,
    package_summary: String,
    patch_sha256: String,
    patch_bytes: u64,
    failed_command: String,
    exit_code: Option<i64>,
    summary: String,
    evidence: String,
    /// The caller cut the evidence itself.
    evidence_truncated: bool,
}

/// The list of at most `most` nonblank texts of at most `longest` bytes; empty when it is left out.
fn texts(
    e: &mut Errors,
    field: &str,
    value: &Option<Value>,
    most: usize,
    longest: usize,
) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    let items = value
        .as_array()
        .filter(|items| items.len() <= most)
        .and_then(|items| {
            let texts = items.iter().map(|item| {
                item.as_str()
                    .filter(|text| !text.trim().is_empty() && text.len() <= longest)
            });
            texts.map(|text| text.map(str::to_owned)).collect()
        });
    items.unwrap_or_else(|| {
        e.add(
            field,
            format!("must be a list of at most {most} texts of 1 to {longest} bytes"),
        );
        Vec::new()
    })
}

fn text(e: &mut Errors, field: &str, value: Option<&str>, longest: usize) -> String {
    let text = value.unwrap_or_default();
    if text.len() > longest {
        e.add(field, format!("must have at most {longest} bytes"));
    }
    text.to_owned()
}

/// The request of `body`. No refusal repeats what the body holds.
fn requested(body: &RepairBody) -> ApiResult<Failure> {
    let mut e = Errors::default();
    let head = e
        .required_str("head_commit", &body.head_commit)
        .map(Commit::parse);
    if head == Some(None) {
        e.add("head_commit", "must be a full Git commit SHA");
    }
    if body.changed_files.is_none() {
        e.add("changed_files", "is required");
    }
    let changed_files = texts(
        &mut e,
        "changed_files",
        &body.changed_files,
        FILES_MAX,
        PATH_MAX,
    );
    let ecosystems = texts(
        &mut e,
        "ecosystems",
        &body.ecosystems,
        ECOSYSTEMS_MAX,
        ECOSYSTEM_MAX,
    );
    let sha256 = e
        .required_str("patch_sha256", &body.patch_sha256)
        .unwrap_or_default();
    if body.patch_sha256.as_ref().is_some_and(Value::is_string)
        && (sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        e.add("patch_sha256", "must be 64 hexadecimal digits");
    }
    let patch_bytes = body.patch_bytes.as_ref().and_then(Value::as_u64);
    if patch_bytes.is_none() {
        e.add("patch_bytes", "must be a whole number from 0");
    }
    let exit_code = match &body.exit_code {
        None | Some(Value::Null) => None,
        Some(value) => {
            let code = value.as_i64();
            if code.is_none() {
                e.add("exit_code", "must be a whole number or null");
            }
            code
        }
    };
    let evidence_truncated = match &body.evidence_truncated {
        None => false,
        Some(Value::Bool(truncated)) => *truncated,
        Some(_) => {
            e.add("evidence_truncated", "must be true or false");
            false
        }
    };
    let command = e.required_str("failed_command", &body.failed_command);
    let summary = e.required_str("sanitized_summary", &body.sanitized_summary);
    for (field, value) in [("failed_command", command), ("sanitized_summary", summary)] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            e.add(field, "must not be blank");
        }
    }
    let failed_command = text(&mut e, "failed_command", command, COMMAND_MAX);
    let summary = text(&mut e, "sanitized_summary", summary, SUMMARY_MAX);
    let packages = e.optional_str("package_summary", &body.package_summary);
    let package_summary = text(&mut e, "package_summary", packages, SUMMARY_MAX);
    let evidence = e.optional_str("evidence_excerpt", &body.evidence_excerpt);
    let evidence = text(&mut e, "evidence_excerpt", evidence, EVIDENCE_MAX);
    let patch_sha256 = sha256.to_ascii_lowercase();
    e.finish()?;
    Ok(Failure {
        head: head.flatten().expect("validated"),
        changed_files,
        ecosystems,
        package_summary,
        patch_sha256,
        patch_bytes: patch_bytes.expect("validated"),
        failed_command,
        exit_code,
        summary,
        evidence,
        evidence_truncated,
    })
}

/// Whether a repair task has the run already. Refuses a run that is neither its workflow's nor a repair task's.
fn handed_off(run: &ProjectScheduleRun, workflow: &WorkflowRun) -> ApiResult<bool> {
    match workflow.lifecycle_phase {
        Phase::HandedOff if run.task_id.is_some() => Ok(true),
        Phase::Running if run.task_id.is_none() => Ok(false),
        Phase::CleaningUp | Phase::Terminal => Err(ended()),
        Phase::Running | Phase::Publishing | Phase::HandedOff => Err(run_owned()),
        Phase::Queued => Err(unclaimed()),
    }
}

/// Hands a run to its repair task. Answers the run with its `task_id`, the same one however often it is asked.
pub(in crate::api::instances) async fn repair(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<RepairBody>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let failure = requested(&body)?;
    let state = (*state).clone();
    // Runs to its end when the caller hangs up, so that the first turn of a task it created goes out.
    let repair = async move { repair_requested(&state, &id, &failure).await };
    let run = laravel::task::spawn(orbit_hub_core::node_rename::carried(repair))
        .await
        .map_err(|error| ApiError::from(laravel::Error::msg(error.to_string())))??;
    Ok(data(run))
}

async fn repair_requested(
    state: &AppState,
    id: &str,
    failure: &Failure,
) -> ApiResult<ProjectScheduleRun> {
    // On its own, as for a completion.
    if db::transaction(async |_| wdb::enforce_deadline(id, Utc::now()).await).await? {
        clean(state, id);
    }
    let (run, workflow) = find(id).await?;
    if handed_off(&run, &workflow)? {
        return Ok(run);
    }
    let handed = hand_off(state, &run, &workflow, failure).await;
    // Whoever took the run in between decides the answer, also when its Instance is already going away.
    let (run, workflow) = find(id).await?;
    if handed_off(&run, &workflow)? {
        return Ok(run);
    }
    handed?;
    Err(ended())
}

/// Creates the repair task of `run` in the run's Instance, or changes nothing.
async fn hand_off(
    state: &AppState,
    run: &ProjectScheduleRun,
    workflow: &WorkflowRun,
    failure: &Failure,
) -> ApiResult<()> {
    let (i, base) = worked(workflow).await?;
    if base == failure.head.as_str() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "workflow.nothing_to_repair",
            "The commit is the one the Instance started from.",
        ));
    }
    let definition = sdb::project_schedule_by_id(&run.project_schedule_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Project schedule"))?;
    let ProjectScheduleSpec::Workflow { workflow: name, .. } = &definition.spec else {
        return Err(ended());
    };
    verify_head(state, &i, &failure.head).await?;
    let source = brief::Source {
        run: &run.id,
        schedule: &definition.name,
        workflow: name,
        base: &base,
    };
    let values = redact::values([&i.environment]);
    let (title, text) = (source.title(), source.brief(failure, &values));
    let prepared = PreparedInstance {
        instance: i.id,
        name: i.name.clone(),
        base_commit: base.clone(),
    };
    let tasks = laravel::resolve::<dyn TaskGroups>().await?;
    transaction(async || {
        if !db::extensions::is_enabled(TASKS).await? {
            return Err(orbit_hub_core::extensions::disabled(TASKS));
        }
        // Another request, a completion or the deadline may be done by now. The update below decides.
        let (run, workflow) = find(&run.id).await?;
        if handed_off(&run, &workflow)? {
            return Err(run_owned());
        }
        let draft = ReadyTaskGroup {
            title: title.clone(),
            brief: text.clone(),
            review: brief::REVIEW,
            items: Vec::new(),
        };
        let task = tasks
            .create_ready_with_instance(i.project_id, &run.id, draft, &prepared)
            .await?;
        if !wdb::hand_off(&run.id, task, i.id, Utc::now()).await? {
            // Its deadline passed meanwhile. Takes the task back.
            return Err(ended());
        }
        Ok(())
    })
    .await
}
