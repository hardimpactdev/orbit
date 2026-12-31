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
//! [`ATTENTION`] is counted by a trigger of the Tasks extension, beside the ones that make its attention events: no Rust code
//! sees one of those happen.
//!
//! Every series belongs to the one epoch in `counter_epoch`. A restart keeps it. A database restore turns the counts
//! back, so it starts another epoch with every series at zero ([`ROTATE`]).
//!
//! Labels are bounded: the first [`KINDS`] Operation kinds and the first [`MODELS`] provider and model pairs of an epoch keep
//! series of their own, and every later one counts as [`OTHER`]. The trigger does the same with the first 64 reasons.

use chrono::Utc;
use laravel::db::Row;
use orbit_extension::counters::{
    BOUNDS, Baseline, CYCLE_BOUNDS, CycleEnd, DELIVERY_BOUNDS, Durations, EndedTask, EventCounters,
    ModelLabel, OPERATION_BOUNDS, ReviewVerdict, Series, TaskResult, TokenCounts,
};

use super::{Operation, Result, Status, json_list, sql, time, ts};

/// How many Operation kinds keep series of their own.
pub const KINDS: i64 = 128;
/// How many provider and model pairs keep series of their own.
pub const MODELS: i64 = 64;
/// The label every later kind, provider and model shares.
pub const OTHER: &str = "other";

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

/// The part of a histogram that holds the sum. The others are its buckets, by upper bound in seconds.
const SUM: &str = "sum";
/// The bucket above the last bound.
const INF: &str = "inf";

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
fn bucket(bounds: &[u32], elapsed: u64) -> String {
    let mut bounds = bounds.iter();
    bounds
        .find(|bound| elapsed <= u64::from(**bound) * 1000)
        .map_or_else(|| INF.to_owned(), u32::to_string)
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

/// Whether the pair keeps series of its own in this epoch: it does already, or fewer than `cap` do.
async fn assigned(family: &'static str, cap: i64, first: &str, second: &str) -> Result<bool> {
    sql("INSERT INTO counter_labels (family, label_1, label_2)
         SELECT ?1, ?2, ?3 WHERE (SELECT count(*) FROM counter_labels WHERE family = ?1) < ?4
         ON CONFLICT DO NOTHING")?
    .bind(family)
    .bind(first)
    .bind(second)
    .bind(cap)
    .statement()
    .await?;
    Ok(sql("SELECT EXISTS (SELECT 1 FROM counter_labels WHERE family = ?1 AND label_1 = ?2 AND label_2 = ?3)")?
        .bind(family)
        .bind(first)
        .bind(second)
        .scalar::<bool>()
        .await?
        .unwrap_or(false))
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
    bounds: &[u32; BOUNDS],
    part: &str,
    value: u64,
    baseline: Baseline,
) {
    if part == SUM {
        histogram.sum_ms = value;
        histogram.baseline = baseline;
        return;
    }
    let own = bounds.iter().position(|bound| bound.to_string() == part);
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
