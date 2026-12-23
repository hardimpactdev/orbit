//! `task:annotator-batch:create` (`POST /api/v1/tasks/annotator-batches`, HTTP only): an annotation batch for a
//! Project's annotator task.
//!
//! Two entries send batches:
//!
//! - **Entry 1, `entry: "thread"`**: the owning Conn thread. It names its `source_environment_id` and
//!   `source_thread_id`; the caller must reach that environment and hold Gateway access, and the task records
//!   `orbit://thread/{environment}/{thread}` as its private source link, which only a caller with Gateway access reads.
//! - **Entry 2, `entry: "annotator"`**: an external Annotator. It names no thread: an external capture never attaches
//!   to whatever thread a person has focused.
//!
//! Every check that asks the Host runs before [`annotation::arrive`], whose transactions refuse Host calls. Both entries
//! then go through [`annotation::arrive`]: the Project's annotator reservation, `batch_id` idempotency and the late
//! batch routing by the reserved task's stage. A batch that finds the Project free creates an interactive task in
//! `backlog` with its start requested. After commit, promotion checks the brief, evidence and runner.
//! A late batch for a task still in `backlog` or `todo` stays held and never joins the brief: it goes as the
//! task's first follow-up turn once the task edits ([`annotation::drain`]).

use std::fmt::Write as _;
use std::sync::Arc;

use orbit_extension::{Caller, ConnEnvironmentAccess, Host, Refusal};
use serde_json::{Map, Value, json};

use crate::annotation::{self, ANNOTATIONS_MAX, Arrival, Route, Stage};
use crate::deliverable::{Deliverable, Errors};
use crate::reservation::BATCH_MAX;
use crate::tasks::{self, BRIEF_MAX, TITLE_MAX};
use crate::trim_text;

/// The body members `task:annotator-batch:create` takes.
const FIELDS: [&str; 9] = [
    "project_id",
    "batch_id",
    "entry",
    "annotations",
    "title",
    "brief",
    "deliverables",
    "source_environment_id",
    "source_thread_id",
];

/// The longest Conn environment or thread ID: both fit a source link (`orbit://thread/{env}/{thread}`, at most 200).
const SOURCE_ID_MAX: usize = 80;

/// Who sent a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// Entry 1: the owning Conn thread.
    Thread,
    /// Entry 2: an external Annotator.
    Annotator,
}

/// One parsed batch request.
#[derive(Debug)]
struct Batch {
    project: i64,
    /// The caller's `batch_id`, trimmed.
    id: String,
    annotations: String,
    title: Option<String>,
    brief: Option<String>,
    deliverables: Option<Vec<Deliverable>>,
    /// Entry 1's `(environment, thread)`; Entry 2 has none.
    source: Option<(String, String)>,
}

fn optional_text(
    e: &mut Errors,
    map: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Option<String> {
    let value = map.get(key).filter(|v| !v.is_null())?;
    let text = e.text("", key, value, max)?;
    if trim_text(&text).is_empty() {
        e.add(key, "must not be blank");
        return None;
    }
    Some(text)
}

/// A Conn environment or thread ID: letters, digits and `.`, `_`, `~`, `:`, `-`, so the source link built from it
/// stays an opaque reference.
fn valid_source_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '~' | ':' | '-'))
}

fn parse(body: &Value) -> Result<Batch, Refusal> {
    let map = body
        .as_object()
        .ok_or_else(|| crate::validation("body: must be a JSON object"))?;
    let mut e = Errors::default();
    for key in map.keys() {
        if !FIELDS.contains(&key.as_str()) {
            e.add(key.clone(), "is not a task:annotator-batch:create field");
        }
    }
    let project = match map.get("project_id").map(tasks::whole) {
        Some(Some(id)) if id >= 1 => Some(id),
        None => {
            e.add("project_id", "is required");
            None
        }
        Some(_) => {
            e.add("project_id", "must be a Project id, a whole number from 1");
            None
        }
    };
    let batch = tasks::required_text(&mut e, map, "", "batch_id", BATCH_MAX)
        .map(|batch| batch.trim().to_owned());
    let entry = match map.get("entry") {
        None | Some(Value::Null) => {
            e.add("entry", "is required");
            None
        }
        Some(Value::String(s)) if s == "thread" => Some(Entry::Thread),
        Some(Value::String(s)) if s == "annotator" => Some(Entry::Annotator),
        Some(_) => {
            e.add("entry", "must be thread or annotator");
            None
        }
    };
    let annotations = tasks::required_text(&mut e, map, "", "annotations", ANNOTATIONS_MAX);
    let title = optional_text(&mut e, map, "title", TITLE_MAX);
    let brief = optional_text(&mut e, map, "brief", BRIEF_MAX);
    let deliverables =
        tasks::optional_deliverables(&mut e, "deliverables", map.get("deliverables"));
    if deliverables.as_ref().is_some_and(Vec::is_empty) {
        e.add("deliverables", "must hold at least one deliverable");
    }
    let mut source_id = |key: &str| {
        let id = optional_text(&mut e, map, key, SOURCE_ID_MAX)?;
        if valid_source_id(&id) {
            Some(id)
        } else {
            e.add(
                key,
                "must be an opaque ID: letters, digits and . _ ~ : - only",
            );
            None
        }
    };
    let environment = source_id("source_environment_id");
    let thread = source_id("source_thread_id");
    let source = match entry {
        Some(Entry::Thread) => {
            for (key, id) in [
                ("source_environment_id", &environment),
                ("source_thread_id", &thread),
            ] {
                if id.is_none() && map.get(key).is_none_or(Value::is_null) {
                    e.add(key, "is required for entry thread");
                }
            }
            environment.zip(thread)
        }
        Some(Entry::Annotator) => {
            for key in ["source_environment_id", "source_thread_id"] {
                if map.contains_key(key) {
                    e.add(
                        key,
                        "is not taken for entry annotator: an external batch never attaches to a thread",
                    );
                }
            }
            None
        }
        None => None,
    };
    // `e` holds an error for every field left `None`.
    e.finish()?;
    let (Some(project), Some(batch), Some(_), Some(annotations)) =
        (project, batch, entry, annotations)
    else {
        unreachable!("every missing field added an error");
    };
    Ok(Batch {
        project,
        id: batch,
        annotations,
        title,
        brief,
        deliverables,
        source,
    })
}

/// The checks that ask the Host, before any transaction. Answers Entry 1's private source link.
async fn authorize(
    host: &dyn Host,
    caller: &Caller,
    batch: &Batch,
) -> Result<Option<String>, Refusal> {
    if host.project_by_id(batch.project).await?.is_none() {
        return Err(Refusal::new(
            404,
            "not_found",
            format!("Project {} not found.", batch.project),
        ));
    }
    let Some((environment, thread)) = &batch.source else {
        return Ok(None);
    };
    let Some(node) = caller.node() else {
        return Err(Refusal::new(
            403,
            "peer.identity_unknown",
            "A thread's annotation batch needs an identified caller.",
        ));
    };
    // A missing environment and one the caller cannot reach answer alike, so neither is disclosed.
    if host
        .conn_environment_access(environment, Some(node))
        .await?
        != ConnEnvironmentAccess::Allowed
    {
        return Err(Refusal::new(
            403,
            "tasks.source_environment_denied",
            "source_environment_id: the caller cannot reach this Conn environment.",
        ));
    }
    if !host.gateway_access(caller).await? {
        return Err(Refusal::new(
            403,
            "node_access.required",
            "A thread's annotation batch records a private source link, which needs Gateway access; a task instance cannot send one.",
        ));
    }
    Ok(Some(format!("orbit://thread/{environment}/{thread}")))
}

/// `text` cut to at most `max` characters at a character boundary, ending with `…` when it was cut.
fn cap(text: &str, max: usize) -> String {
    let text = trim_text(text);
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// The batch's title: the given one, else its first non-blank annotation line.
fn title(batch: &Batch) -> String {
    if let Some(title) = &batch.title {
        return cap(title, TITLE_MAX);
    }
    let first = batch
        .annotations
        .lines()
        .map(trim_text)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    cap(&format!("Annotations: {first}"), TITLE_MAX)
}

/// The batch's brief: the given one, else a brief that meets the todo brief contract around the annotations, which a
/// fence keeps from adding headings of their own. Annotations beyond [`BRIEF_MAX`] are cut, and the brief says so.
fn brief(batch: &Batch) -> String {
    if let Some(brief) = &batch.brief {
        return cap(brief, BRIEF_MAX);
    }
    let longest = |mark: char| {
        batch
            .annotations
            .split(|c| c != mark)
            .map(str::len)
            .max()
            .unwrap_or(0)
    };
    let fence = "~".repeat(longest('~').max(2) + 1);
    let head = format!(
        "**Problem:**\n- Annotation batch `{}` reports what needs to change in this Project:\n\n{fence}text\n",
        batch.id
    );
    let tail = format!(
        "\n{fence}\n\n**Expected outcome:**\n- Every annotation in the batch is addressed.\n\n\
         **Guardrails:**\n- Must hold: change only what the annotations ask for, without regressions elsewhere.\n\
         - Ask about an annotation that is ambiguous or conflicts with the Project's scope instead of guessing.\n\n\
         **Proof:**\n- Verify each annotation in the batch is addressed, one by one.\n"
    );
    let note = "\n[The batch was cut here to fit the brief.]";
    let room = BRIEF_MAX - head.chars().count() - tail.chars().count();
    let text = trim_text(&batch.annotations);
    let mut body = String::with_capacity(text.len());
    if text.chars().count() <= room {
        body.push_str(text);
    } else {
        let kept: String = text.chars().take(room - note.chars().count()).collect();
        let _ = write!(body, "{}{note}", kept.trim_end());
    }
    format!("{head}{body}{tail}")
}

/// The default deliverable of a batch that names none: a review that the batch is addressed.
fn default_deliverables() -> Vec<Deliverable> {
    vec![Deliverable::Review {
        id: "annotations-addressed".into(),
        description: "Verify every annotation in the batch is addressed without regressions."
            .into(),
    }]
}

fn route_name(route: Route) -> &'static str {
    match route {
        Route::Created => "created",
        Route::Held => "held",
        Route::Turn => "turn",
        Route::Correction => "correction",
    }
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Pending => "pending",
        Stage::Editing => "editing",
        Stage::Finishing => "finishing",
        Stage::PullRequestOpen => "pull_request_open",
        Stage::Ended => "ended",
    }
}

/// `task:annotator-batch:create`: answers where the batch went, and whether it created its task.
pub(crate) async fn create(
    host: &Arc<dyn Host>,
    caller: &Caller,
    body: &Value,
) -> Result<(bool, Value), Refusal> {
    let batch = parse(body)?;
    let source_link = authorize(&**host, caller, &batch).await?;
    let (title, brief) = (title(&batch), brief(&batch));
    let deliverables = batch
        .deliverables
        .clone()
        .unwrap_or_else(default_deliverables);
    let project = batch.project;
    // Runs in the reservation's transaction, perhaps more than once: it asks the Host nothing.
    let arrival: Arrival = annotation::arrive(host, project, &batch.id, &batch.annotations, || {
        tasks::create_annotator_task(
            project,
            title.clone(),
            brief.clone(),
            deliverables.clone(),
            source_link.clone(),
        )
    })
    .await?;
    if arrival.replayed && arrival.route == Route::Created {
        crate::tasks::promote(arrival.task).await;
    }
    let status = tasks::find(arrival.task).await?.status;
    let created = arrival.route == Route::Created && !arrival.replayed;
    Ok((
        created,
        json!({
            "task_id": arrival.task,
            "route": route_name(arrival.route),
            "stage": arrival.stage.map(stage_name),
            "replayed": arrival.replayed,
            "carried": arrival.carried,
            "held_batches": annotation::held(arrival.task).await?,
            "status": status,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(annotations: &str) -> Batch {
        parse(&json!({
            "project_id": 1, "batch_id": "b", "entry": "annotator", "annotations": annotations,
        }))
        .unwrap()
    }

    #[test]
    fn annotator_batch_caps_its_derived_title_and_brief() {
        let long = format!("{}\n{}", "x".repeat(400), "y~~~~z ".repeat(2_000));
        let batch = batch(&long[..ANNOTATIONS_MAX.min(long.len())]);
        let title = title(&batch);
        assert_eq!(title.chars().count(), TITLE_MAX);
        assert!(title.starts_with("Annotations: xxx") && title.ends_with('…'));
        let brief = brief(&batch);
        assert!(
            brief.chars().count() <= BRIEF_MAX,
            "{}",
            brief.chars().count()
        );
        assert!(brief.contains("[The batch was cut here to fit the brief.]"));
        // A fence longer than any tilde run in the batch keeps the brief's own sections.
        assert!(brief.contains("\n~~~~~text\n"), "{brief}");
        let ready =
            crate::brief::assert_leaves_backlog(&brief, None, Some(&default_deliverables()), &[]);
        assert!(ready.is_ok(), "{ready:?}");
    }

    #[test]
    fn annotator_batch_validates_its_body() {
        let refused = |body: Value| parse(&body).unwrap_err().message;
        let message = refused(json!({
            "project_id": 0, "batch_id": "", "entry": "other", "annotations": " ", "thread_link": "x",
        }));
        for field in [
            "project_id",
            "batch_id",
            "entry",
            "annotations",
            "thread_link",
        ] {
            assert!(
                message.contains(&format!("{field}: ")),
                "{field}: {message}"
            );
            assert!(
                !message.contains(&format!(".{field}")),
                "{field}: {message}"
            );
        }
        let message = refused(json!({
            "project_id": 1, "batch_id": "b", "entry": "annotator", "annotations": "a",
            "source_environment_id": "env", "source_thread_id": "t",
        }));
        assert!(message.contains("source_environment_id") && message.contains("source_thread_id"));
        let message = refused(json!({
            "project_id": 1, "batch_id": "b", "entry": "thread", "annotations": "a",
            "source_thread_id": "a/b",
        }));
        assert!(
            message.contains("source_environment_id: is required"),
            "{message}"
        );
        assert!(
            message.contains("source_thread_id: must be an opaque ID"),
            "{message}"
        );
        let message = refused(json!({
            "project_id": 1, "batch_id": "b", "entry": "annotator",
            "annotations": "a".repeat(ANNOTATIONS_MAX + 1), "deliverables": [],
        }));
        assert!(
            message.contains("annotations") && message.contains("deliverables"),
            "{message}"
        );
    }
}
