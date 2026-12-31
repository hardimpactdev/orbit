//! The Hub's durable event counters, which Metrics exposes to Prometheus ([`read`]).
//!
//! Each event is counted once, as the last writes of the transaction that ends it first: a finished Operation
//! ([`super::finish_operation_in_tx`]), a production deploy ([`super::deployments::finish`]) and a top-level task with its
//! final tokens (`Host::count_ended_task`). The merge of a task (`Host::count_task_merge`) and each review
//! (`Host::count_task_review`) are events of their own, which can be days before the end. So is what production makes of a
//! merge (`Host::count_delivered_merge`), once its first production release is known: a deploy and the merges it brought count
//! apart. A rollback takes the count with it, and a repeated end finds the event ended. Counting needs no switch, no network
//! and no history: it reads the event's own record and never the node it names.
//!
//! A recorded command ([`super::activities::insert`]) and the end of a schedule's run are events as well. A run that a node
//! reports counts with the report ([`count_reported_run`]), and one that the Hub started where its history ends it
//! ([`super::schedules`]). Neither moves the other.
//!
//! [`ATTENTION`] is counted by a trigger of the Tasks extension, beside the ones that make its attention events: no Rust code
//! sees one of those happen.
//!
//! Every series belongs to the one epoch in `counter_epoch`. A restart keeps it. A database restore turns the counts
//! back, so it starts another epoch with every series at zero ([`ROTATE`]).
//!
//! Labels are bounded: the first [`KINDS`] Operation kinds and the first [`MODELS`] provider and model pairs of an epoch keep
//! series of their own, and every later one counts as [`OTHER`]. The trigger does the same with the first 64 reasons. So do the
//! first [`COMMANDS`] commands and [`SCHEDULES`] schedules, and for each command its callers and codes, up to [`CALLERS`] and
//! [`CODES`] pairs in all. A command beyond such a pair keeps its name, so its total stays right.

use chrono::{DateTime, TimeDelta, Utc};
use laravel::db::Row;
use orbit_extension::counters::{
    BOUNDS, Baseline, Bounds, COMMAND_BOUNDS, CYCLE_BOUNDS, CycleEnd, DELIVERY_BOUNDS, Durations,
    EndedTask, EventCounters, ModelLabel, OPERATION_BOUNDS, ReviewVerdict, SCHEDULE_BOUNDS, Series,
    TaskResult, TokenCounts, bound_label,
};
use orbit_proto::{ScheduleRun, ScheduleRunStatus, ScheduleRunTrigger};

use super::{
    Operation, Result, Status, activities::NewActivity, json_list, schedules::run_status, sql,
    time, ts,
};

/// How many Operation kinds keep series of their own.
pub const KINDS: i64 = 128;
/// How many provider and model pairs keep series of their own.
pub const MODELS: i64 = 64;
/// How many commands keep series of their own.
pub const COMMANDS: i64 = 128;
/// How many pairs of a command and its caller keep series of their own.
pub const CALLERS: i64 = 512;
/// How many pairs of a command and its error code keep series of their own.
pub const CODES: i64 = 256;
/// How many schedules keep series of their own.
pub const SCHEDULES: i64 = 128;
/// The label that every later value shares, and every one that does not look like the constant or ID it should be.
pub const OTHER: &str = "other";
/// The `caller` of what the Hub does itself.
pub const HUB: &str = "orbit";
/// The `caller` of a request that was refused before its node was known, and the `code` of a failed command that was recorded
/// without one.
pub const UNKNOWN: &str = "unknown";
/// How long before the newest counted end of a Schedule another end is still told from a repeated one.
pub const REPORTS_KEPT: TimeDelta = TimeDelta::days(7);

/// Starts another epoch with every known series at zero. A restore runs it on the copy it is about to install, if that
/// has the tables: an older one gets its first epoch from the migration.
pub const ROTATE: &str = "
    UPDATE counter_epoch SET epoch = lower(hex(randomblob(16))),
        started_at = strftime('%Y-%m-%d %H:%M:%f+00:00', 'now');
    UPDATE counters SET value = 0, baseline_at = (SELECT started_at FROM counter_epoch), from_zero = 1;";

/// The largest count a Prometheus sample holds exactly. A counter stays there.
const MAX: u64 = (1 << 53) - 1;

const OPERATIONS: &str = "operations";
const OPERATION_MS: &str = "operation_ms";
const DEPLOYS: &str = "deploys";
/// By Project and part, as in [`OPERATION_MS`].
const DELIVERY_MS: &str = "delivery_ms";
const TASKS: &str = "tasks";
const MERGES: &str = "merges";
const REVIEWS: &str = "reviews";
/// By Project and reason.
const ATTENTION: &str = "attention";
/// By Project, [`CycleEnd`] and part, as in [`OPERATION_MS`].
const CYCLE_MS: &str = "cycle_ms";
const TOKENS: &str = "tokens";
const UNATTRIBUTED: &str = "unattributed";
/// By command, caller and status.
const COMMAND: &str = "commands";
/// By command and code.
const COMMAND_ERRORS: &str = "command_errors";
/// By command and part, as in [`OPERATION_MS`].
const COMMAND_MS: &str = "command_ms";
/// By schedule and status.
const SCHEDULE_RUNS: &str = "schedule_runs";
/// By schedule and part, as in [`OPERATION_MS`].
const SCHEDULE_MS: &str = "schedule_ms";

/// The part of a histogram that holds the sum. The others are its buckets, by upper bound in seconds.
const SUM: &str = "sum";
/// The bucket above the last bound.
const INF: &str = "inf";

/// The results of a command, and of a run that a node reports.
const SUCCEEDED: &str = run_status::SUCCEEDED;
const FAILED: &str = run_status::FAILED;

const FINISHED: [Status; 3] = [Status::Succeeded, Status::Failed, Status::Cancelled];
const DEPLOYED: [bool; 2] = [true, false];

const fn deploy_result(succeeded: bool) -> &'static str {
    if succeeded {
        super::deployments::status::SUCCEEDED
    } else {
        super::deployments::status::FAILED
    }
}

/// One row of `counters`: its series, its labels, and what to add to it.
type Cell<'a> = (&'static str, &'a str, &'a str, &'a str, u64);

/// The part of a histogram with `bounds` that an observation of `elapsed` milliseconds is in.
fn bucket(bounds: &Bounds, elapsed: u64) -> String {
    let mut bounds = bounds.iter();
    bounds
        .find(|bound| elapsed <= u64::from(**bound))
        .map_or_else(|| INF.to_owned(), |bound| bound_label(*bound))
}

/// Records the cells of `known` that are not there yet at zero.
async fn expect(known: &[Cell<'_>]) -> Result<()> {
    sql(
        "INSERT INTO counters (series, label_1, label_2, label_3, value, baseline_at, from_zero)
         SELECT value ->> 0, value ->> 1, value ->> 2, value ->> 3, 0, ?2, 1 FROM json_each(?1) WHERE true
         ON CONFLICT DO NOTHING",
    )?
    .bind(json_list(known)?)
    .bind(ts(Utc::now()))
    .statement()
    .await?;
    Ok(())
}

/// Adds to the cells of `hits`, in their order. One that is not there yet starts with its first count, so it has no zero.
async fn add(hits: &[Cell<'_>]) -> Result<()> {
    sql(
        "INSERT INTO counters (series, label_1, label_2, label_3, value, baseline_at, from_zero)
         SELECT value ->> 0, value ->> 1, value ->> 2, value ->> 3, min(value ->> 4, ?3), ?2, 0
         FROM json_each(?1) WHERE true ORDER BY key
         ON CONFLICT DO UPDATE SET value = min(value + excluded.value, ?3)",
    )?
    .bind(json_list(hits)?)
    .bind(ts(Utc::now()))
    .bind(i64::try_from(MAX).unwrap_or(i64::MAX))
    .statement()
    .await?;
    Ok(())
}

/// Whether `label` looks like the constant or model ID it should be, and not like free text.
fn is_label(label: &str) -> bool {
    (1..=100).contains(&label.len())
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:/@+[]".contains(&c))
}

/// Whether `label` looks like a command or an error code: lowercase words with `:` or `.` between them, or one word without
/// digits. A path, a token and free text do not.
#[must_use]
pub fn is_constant(label: &str) -> bool {
    let word = |c: u8| c.is_ascii_lowercase() || c == b'_';
    is_label(label)
        && label.starts_with(|c: char| c.is_ascii_lowercase())
        && (label.bytes().all(word)
            || label.contains([':', '.'])
                && label
                    .bytes()
                    .all(|c| word(c) || c.is_ascii_digit() || b"-.:".contains(&c)))
}

/// Whether the pair has series of its own in this epoch already.
async fn known(family: &'static str, first: &str, second: &str) -> Result<bool> {
    Ok(sql("SELECT EXISTS (SELECT 1 FROM counter_labels WHERE family = ?1 AND label_1 = ?2 AND label_2 = ?3)")?
        .bind(family)
        .bind(first)
        .bind(second)
        .scalar::<bool>()
        .await?
        .unwrap_or(false))
}

/// Whether the pair keeps series of its own in this epoch: it does already, or fewer than `cap` do.
async fn assigned(family: &'static str, cap: i64, first: &str, second: &str) -> Result<bool> {
    // Nearly every event has labels that are there, so this comes first and writes nothing.
    if known(family, first, second).await? {
        return Ok(true);
    }
    let added = sql("INSERT INTO counter_labels (family, label_1, label_2)
         SELECT ?1, ?2, ?3 WHERE (SELECT count(*) FROM counter_labels WHERE family = ?1) < ?4
         ON CONFLICT DO NOTHING")?
    .bind(family)
    .bind(first)
    .bind(second)
    .bind(cap)
    .update()
    .await?;
    Ok(added > 0)
}

async fn kind_label(kind: &str) -> Result<&str> {
    let own = is_label(kind) && assigned("kind", KINDS, kind, "").await?;
    Ok(if own { kind } else { OTHER })
}

async fn model_labels(model: &ModelLabel) -> Result<(&str, &str)> {
    let (provider, model) = (model.provider.as_str(), model.model.as_str());
    let own =
        is_label(provider) && is_label(model) && assigned("model", MODELS, provider, model).await?;
    Ok(if own {
        (provider, model)
    } else {
        (OTHER, OTHER)
    })
}

/// The series of the Operations of `kind` on `node`, as `operations.node` holds it.
fn operation_cells<'a>(kind: &'a str, node: &'a str) -> Vec<Cell<'a>> {
    FINISHED
        .iter()
        .map(|status| (OPERATIONS, kind, node, status.as_str(), 0))
        .chain([(OPERATION_MS, kind, SUM, "", 0)])
        .collect()
}

/// Records the series of an Operation that is still open, while it stands at zero.
pub(super) async fn expect_operation(kind: &str, node: &str) -> Result<()> {
    let kind = kind_label(kind).await?;
    expect(&operation_cells(kind, node)).await
}

/// Counts Operation `op`, which this transaction ended or recorded as ended.
pub(super) async fn count_operation(op: &Operation) -> Result<()> {
    let row = sql("SELECT kind, node, status, created_at, coalesce(finished_at, ?2) FROM operations WHERE id = ?1")?
        .bind(op.id.to_string())
        .bind(ts(Utc::now()))
        .select_one()
        .await?
        .ok_or_else(|| laravel::Error::msg("the counted operation is missing"))?;
    let (kind, node, status): (String, String, String) =
        (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
    // A clock that was set back makes no negative time.
    let elapsed = u64::try_from((time(&row, 4)? - time(&row, 3)?).num_milliseconds()).unwrap_or(0);
    let bucket = bucket(&OPERATION_BOUNDS, elapsed);
    let kind = kind_label(&kind).await?;
    add(&[
        (OPERATIONS, kind, &node, &status, 1),
        (OPERATION_MS, kind, &bucket, "", 1),
        (OPERATION_MS, kind, SUM, "", elapsed),
    ])
    .await?;
    expect(&operation_cells(kind, &node)).await
}

/// Counts the command of `activity`, which this transaction recorded, for its node or else for `nobody`: [`HUB`] or
/// [`UNKNOWN`]. What the request sent is in none of its labels.
pub(super) async fn count_command(activity: &NewActivity, nobody: &'static str) -> Result<()> {
    let mut command = activity.command.as_str();
    let mut caller = activity.caller_node.as_deref().unwrap_or(nobody);
    // Nearly every command came from this caller before. Then both have their series, and each result has at least its zero.
    let known = known("caller", command, caller).await?;
    if !known {
        if !(is_constant(command) && assigned("command", COMMANDS, command, "").await?) {
            command = OTHER;
        }
        if !(is_label(caller) && assigned("caller", CALLERS, command, caller).await?) {
            caller = OTHER;
        }
    }
    let elapsed = u64::try_from(activity.duration_ms).unwrap_or(0).min(MAX);
    let bucket = bucket(&COMMAND_BOUNDS, elapsed);
    let mut hits = vec![
        (COMMAND, command, caller, activity.status, 1),
        (COMMAND_MS, command, &bucket, "", 1),
        (COMMAND_MS, command, SUM, "", elapsed),
    ];
    if activity.status == FAILED {
        let code = activity.error_code.as_deref().unwrap_or(UNKNOWN);
        let own = is_constant(code) && assigned("code", CODES, command, code).await?;
        let code = if own { code } else { OTHER };
        hits.push((COMMAND_ERRORS, command, code, "", 1));
    }
    add(&hits).await?;
    if known {
        return Ok(());
    }
    expect(&[SUCCEEDED, FAILED].map(|status| (COMMAND, command, caller, status, 0))).await
}

/// Counts the run of Schedule `schedule` that its node reported, unless it counted before. A node sends a run until it has
/// an answer, and the runs it kept in no order, so the last run alone does not tell. `counted_schedule_runs` holds the ends of
/// the [`REPORTS_KEPT`] before the newest one. An end from before that is in doubt and does not count.
pub async fn count_reported_run(schedule: &str, run: &ScheduleRun) -> Result<()> {
    let first = sql(
        "INSERT INTO counted_schedule_runs (schedule_id, finished_at, trigger)
         SELECT ?1, ?2, ?3 WHERE ?2 >= coalesce(
             (SELECT max(finished_at) FROM counted_schedule_runs WHERE schedule_id = ?1), ?2) - ?4
         ON CONFLICT DO NOTHING",
    )?
    .bind(schedule)
    .bind(run.finished_at.timestamp_millis())
    .bind(run.trigger.map_or("", ScheduleRunTrigger::as_str))
    .bind(REPORTS_KEPT.num_milliseconds())
    .update()
    .await?;
    if first == 0 {
        return Ok(());
    }
    sql(
        "DELETE FROM counted_schedule_runs WHERE schedule_id = ?1 AND finished_at <
             (SELECT max(finished_at) FROM counted_schedule_runs WHERE schedule_id = ?1) - ?2",
    )?
    .bind(schedule)
    .bind(REPORTS_KEPT.num_milliseconds())
    .delete()
    .await?;
    let status = match run.status {
        ScheduleRunStatus::Success => SUCCEEDED,
        ScheduleRunStatus::Error => FAILED,
    };
    count_schedule_run(schedule, status, run.started_at, run.finished_at).await
}

/// Counts a run of `schedule` that this transaction ended with `status`. Without a start it has no duration.
pub(super) async fn count_schedule_run(
    schedule: &str,
    status: &str,
    started_at: Option<DateTime<Utc>>,
    finished_at: DateTime<Utc>,
) -> Result<()> {
    let own = is_label(schedule) && assigned("schedule", SCHEDULES, schedule, "").await?;
    let schedule = if own { schedule } else { OTHER };
    // As for an Operation, a clock that was set back makes no negative time.
    let elapsed = started_at
        .map(|start| u64::try_from((finished_at - start).num_milliseconds()).unwrap_or(0));
    let part = elapsed.map(|elapsed| (bucket(&SCHEDULE_BOUNDS, elapsed), elapsed));
    let mut hits = vec![(SCHEDULE_RUNS, schedule, status, "", 1)];
    if let Some((bucket, elapsed)) = &part {
        hits.push((SCHEDULE_MS, schedule, bucket, "", 1));
        hits.push((SCHEDULE_MS, schedule, SUM, "", *elapsed));
    }
    add(&hits).await?;
    expect(&[
        (SCHEDULE_RUNS, schedule, SUCCEEDED, "", 0),
        (SCHEDULE_RUNS, schedule, FAILED, "", 0),
        (SCHEDULE_MS, schedule, SUM, "", 0),
    ])
    .await
}

fn deploy_cells(project: &str) -> [Cell<'_>; 2] {
    DEPLOYED.map(|succeeded| (DEPLOYS, project, deploy_result(succeeded), "", 0))
}

/// The series that every Project has for its tasks. Those of [`ATTENTION`] start with their first event.
fn task_cells(project: &str) -> Vec<Cell<'_>> {
    let results = TaskResult::ALL.map(|result| (TASKS, project, result.as_str(), "", 0));
    let verdicts = ReviewVerdict::ALL.map(|verdict| (REVIEWS, project, verdict.as_str(), "", 0));
    let cycles = CycleEnd::ALL.map(|end| (CYCLE_MS, project, end.as_str(), SUM, 0));
    let merges = [(MERGES, project, "", "", 0)];
    [&results[..], &verdicts, &cycles, &merges].concat()
}

/// The highest ID of a Project that has series, 0 without any. They outlive the Project, so no other one may take its ID.
pub(super) async fn newest_project() -> Result<i64> {
    Ok(sql(
        "SELECT COALESCE(max(CAST(label_1 AS INTEGER)), 0) FROM counters WHERE series IN (?1, ?2)",
    )?
    .bind(TASKS)
    .bind(DEPLOYS)
    .scalar()
    .await?
    .unwrap_or(0))
}

/// Records the series of a new Project.
pub(super) async fn expect_project(project: i64) -> Result<()> {
    let project = project.to_string();
    let deliveries = [(DELIVERY_MS, project.as_str(), SUM, "", 0)];
    expect(
        &[
            &task_cells(&project)[..],
            &deploy_cells(&project),
            &deliveries,
        ]
        .concat(),
    )
    .await
}

/// Counts a deploy of a production Instance of `project`, which this transaction ended.
pub(super) async fn count_deploy(project: i64, succeeded: bool) -> Result<()> {
    let project = project.to_string();
    add(&[(DEPLOYS, &project, deploy_result(succeeded), "", 1)]).await?;
    expect(&deploy_cells(&project)).await
}

/// Counts a merge of `project` that went live after `delay`. It leaves the count of deploys alone.
pub async fn count_delivery(project: i64, delay: std::time::Duration) -> Result<()> {
    let project = project.to_string();
    let elapsed = u64::try_from(delay.as_millis()).unwrap_or(MAX).min(MAX);
    let bucket = bucket(&DELIVERY_BOUNDS, elapsed);
    add(&[
        (DELIVERY_MS, &project, &bucket, "", 1),
        (DELIVERY_MS, &project, SUM, "", elapsed),
    ])
    .await
}

/// Records the token series of `models` at zero.
pub async fn expect_models(models: &[ModelLabel]) -> Result<()> {
    for model in models {
        let (provider, model) = model_labels(model).await?;
        expect(&TokenCounts::TYPES.map(|kind| (TOKENS, provider, model, kind, 0))).await?;
    }
    Ok(())
}

/// Counts `event` of a task of `project`, and with `elapsed` how long the task took up to `end`.
async fn count_with_cycle(event: Cell<'_>, end: CycleEnd, elapsed: Option<u64>) -> Result<()> {
    let project = event.1;
    let part = elapsed.map(|elapsed| (bucket(&CYCLE_BOUNDS, elapsed), elapsed));
    let mut hits = vec![event];
    if let Some((bucket, elapsed)) = &part {
        hits.push((CYCLE_MS, project, end.as_str(), bucket, 1));
        hits.push((CYCLE_MS, project, end.as_str(), SUM, *elapsed));
    }
    add(&hits).await?;
    expect(&task_cells(project)).await
}

/// Counts the merge of a top-level task of `project`, which this transaction recorded, `elapsed` milliseconds after its start.
pub async fn count_merge(project: i64, elapsed: Option<u64>) -> Result<()> {
    let project = project.to_string();
    count_with_cycle((MERGES, &project, "", "", 1), CycleEnd::Merge, elapsed).await
}

/// Counts a review of a task of `project`, which this transaction recorded.
pub async fn count_review(project: i64, verdict: ReviewVerdict) -> Result<()> {
    let project = project.to_string();
    add(&[(REVIEWS, &project, verdict.as_str(), "", 1)]).await?;
    expect(&task_cells(&project)).await
}

/// Counts a top-level task that this transaction ended, and then its final tokens.
pub async fn count_task(ended: &EndedTask) -> Result<()> {
    let project = ended.project_id.to_string();
    let event = (TASKS, project.as_str(), ended.result.as_str(), "", 1);
    count_with_cycle(event, CycleEnd::Completion, ended.cycle_ms).await?;
    let mut hits = Vec::new();
    let types = |tokens: TokenCounts| {
        let counts = TokenCounts::TYPES.into_iter().zip(tokens.values());
        counts.filter(|(_, count)| *count > 0)
    };
    for (model, tokens) in &ended.tokens {
        let (provider, model) = model_labels(model).await?;
        hits.extend(types(*tokens).map(|(kind, n)| (TOKENS, provider, model, kind, n.min(MAX))));
    }
    hits.extend(
        types(ended.unattributed).map(|(kind, n)| (UNATTRIBUTED, kind, "", "", n.min(MAX))),
    );
    add(&hits).await?;
    expect(&TokenCounts::TYPES.map(|kind| (UNATTRIBUTED, kind, "", "", 0))).await?;
    for (model, _) in &ended.tokens {
        expect_models(std::slice::from_ref(model)).await?;
    }
    Ok(())
}

/// The epoch that every counter belongs to now. A Project's ID is only its own within one: a restore turns the IDs back.
pub async fn epoch() -> Result<uuid::Uuid> {
    let epoch = sql("SELECT epoch FROM counter_epoch")?
        .scalar::<String>()
        .await?
        .ok_or_else(|| laravel::Error::msg("the event counters have no epoch"))?;
    uuid::Uuid::parse_str(&epoch)
        .map_err(|_| laravel::Error::msg("the epoch of the event counters is unreadable"))
}

/// The epoch and all of its series, from one statement.
pub async fn read() -> Result<EventCounters> {
    let rows = sql(
        "SELECT e.epoch, e.started_at, c.series, c.label_1, c.label_2, c.label_3, c.value, c.baseline_at, c.from_zero
         FROM counter_epoch e LEFT JOIN counters c ORDER BY c.series, c.label_1, c.label_2, c.label_3",
    )?
    .select()
    .await?;
    let first = rows
        .first()
        .ok_or_else(|| laravel::Error::msg("the event counters have no epoch"))?;
    let mut all = EventCounters {
        epoch: first.try_get(0)?,
        started_at: time(first, 1)?,
        operations: Vec::new(),
        durations: Vec::new(),
        deploys: Vec::new(),
        deliveries: Vec::new(),
        tasks: Vec::new(),
        merges: Vec::new(),
        reviews: Vec::new(),
        attention: Vec::new(),
        cycles: Vec::new(),
        tokens: Vec::new(),
        unattributed: Vec::new(),
        commands: Vec::new(),
        command_errors: Vec::new(),
        command_durations: Vec::new(),
        schedule_runs: Vec::new(),
        schedule_durations: Vec::new(),
    };
    for row in &rows {
        let Some(series) = row.try_get::<Option<String>>(2)? else {
            break;
        };
        let [one, two, three]: [String; 3] = [row.try_get(3)?, row.try_get(4)?, row.try_get(5)?];
        let value = u64::try_from(row.try_get::<i64>(6)?).unwrap_or(0);
        let baseline = baseline(row)?;
        match series.as_str() {
            OPERATIONS => all
                .operations
                .push(counter([one, two, three], value, baseline)),
            TOKENS => all.tokens.push(counter([one, two, three], value, baseline)),
            TASKS => all.tasks.push(counter([one, two], value, baseline)),
            DEPLOYS => all.deploys.push(counter([one, two], value, baseline)),
            REVIEWS => all.reviews.push(counter([one, two], value, baseline)),
            ATTENTION => all.attention.push(counter([one, two], value, baseline)),
            MERGES => all.merges.push(counter([one], value, baseline)),
            UNATTRIBUTED => all.unattributed.push(counter([one], value, baseline)),
            COMMAND => all
                .commands
                .push(counter([one, two, three], value, baseline)),
            COMMAND_ERRORS => all
                .command_errors
                .push(counter([one, two], value, baseline)),
            SCHEDULE_RUNS => all.schedule_runs.push(counter([one, two], value, baseline)),
            COMMAND_MS => {
                let own = histogram(&mut all.command_durations, [one], baseline);
                observe(own, &COMMAND_BOUNDS, &two, value, baseline);
            }
            SCHEDULE_MS => {
                let own = histogram(&mut all.schedule_durations, [one], baseline);
                observe(own, &SCHEDULE_BOUNDS, &two, value, baseline);
            }
            OPERATION_MS => {
                let own = histogram(&mut all.durations, [one], baseline);
                observe(own, &OPERATION_BOUNDS, &two, value, baseline);
            }
            DELIVERY_MS => {
                let own = histogram(&mut all.deliveries, [one], baseline);
                observe(own, &DELIVERY_BOUNDS, &two, value, baseline);
            }
            CYCLE_MS => {
                let own = histogram(&mut all.cycles, [one, two], baseline);
                observe(own, &CYCLE_BOUNDS, &three, value, baseline);
            }
            _ => {}
        }
    }
    Ok(all)
}

const fn counter<const LABELS: usize>(
    labels: [String; LABELS],
    value: u64,
    baseline: Baseline,
) -> Series<LABELS> {
    Series {
        labels,
        value,
        baseline,
    }
}

/// The histogram with `labels`. The rows of one follow each other, so it is the last of `all` or a new one.
fn histogram<const LABELS: usize>(
    all: &mut Vec<Durations<LABELS>>,
    labels: [String; LABELS],
    baseline: Baseline,
) -> &mut Durations<LABELS> {
    if all.last().is_none_or(|last| last.labels != labels) {
        all.push(Durations {
            labels,
            cumulative: [0; BOUNDS + 1],
            sum_ms: 0,
            baseline,
        });
    }
    let last = all.len() - 1;
    &mut all[last]
}

/// Adds the row of one `part` to `histogram`.
fn observe<const LABELS: usize>(
    histogram: &mut Durations<LABELS>,
    bounds: &Bounds,
    part: &str,
    value: u64,
    baseline: Baseline,
) {
    if part == SUM {
        histogram.sum_ms = value;
        histogram.baseline = baseline;
        return;
    }
    let own = bounds.iter().position(|bound| bound_label(*bound) == part);
    for count in &mut histogram.cumulative[own.unwrap_or(BOUNDS)..] {
        *count += value;
    }
}

fn baseline(row: &Row) -> Result<Baseline> {
    Ok(Baseline {
        at: time(row, 7)?,
        zero: row.try_get(8)?,
    })
}

#[cfg(test)]
mod tests;
