//! The Dashboard in one read (`GET /api/v1/insights/dashboard`).
//!
//! The Hub resolves once what the caller reaches and takes the time once. Every source gets both, and all of them are asked at the
//! same time, each within [`BUDGET`]. One that is off, late or broken is a gap in the answer that says why, and the others stay.
//!
//! The Hub adds nothing up: the Metrics node owns the arithmetic of its series, Plausible counts distinct visitors, and the items
//! are the first few of an index. How many requests are made depends on the sources and the tracked sites, never on how many
//! tasks, Operations or deploys there are.

use std::{
    collections::{BTreeSet, HashMap},
    ops::Range,
    time::Duration,
};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
    http::StatusCode,
};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::{
    Host,
    dashboard::{
        Change, Compared, Count, Coverage, Disk, Models, Omission, OperationKinds, Period,
        Projects, Query, Reason, Reply, Scope, Series, Window,
    },
    insights::{
        AiLimits, AiLimitsSource, AiProviderLimits, Gap, Item, Items, MetricsSource, NAMED_ITEMS,
        Reference, Site, Sites, TaskItemsSource, Visitors, VisitorsSource,
    },
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState,
    access::Caller,
    api::{Api, ApiError, ApiResult},
    db::{self, FinishedFilter, Status, deployments::ProductionFilter},
};

pub(crate) mod ci;
pub(crate) mod databases;
mod processes;
mod pull_requests;
pub(crate) mod routes;
pub(crate) mod runs;

/// How long one source may take. The Metrics node and Plausible stop by themselves before that, and then keep what they have.
const BUDGET: Duration = Duration::from_secs(20);

pub(crate) fn routes(route: &mut Api<'_>) {
    route.get("insights:dashboard", "/insights/dashboard", show);
    route.get("insights:routes", "/insights/routes", routes::show);
    route.get("insights:activity", "/insights/activity", runs::activity);
    route.get("insights:schedules", "/insights/schedules", runs::schedules);
    route.get("insights:processes", "/insights/processes", processes::show);
    let pull_requests = pull_requests::show;
    route.get(
        "insights:pull-requests",
        "/insights/pull-requests",
        pull_requests,
    );
    route.get("insights:ci", "/insights/ci", ci::show);
    route.get("insights:databases", "/insights/databases", databases::show);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    period: Period,
}

#[derive(Serialize)]
struct Body {
    data: Dashboard,
}

async fn show(
    state: Inject<AppState>,
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let data = read(&state, &*host, &caller, ask.period, Utc::now()).await?;
    Ok(Json(Body { data }))
}

/// What an answer is about. Everything in it is about the time [`Self::end`].
#[derive(Debug, Serialize)]
struct Frame {
    period: Period,
    scope: Reached,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    step_seconds: i64,
    /// How many numbers each series has in each window.
    buckets: usize,
    /// Whether the window ends before its last bucket does.
    last_partial: bool,
    previous: Window,
}

impl Frame {
    fn new(period: Period, fleet: bool, end: DateTime<Utc>) -> Self {
        let (window, step) = (period.current(end), period.bucket());
        let parts = window.split(step);
        Self {
            period,
            scope: if fleet {
                Reached::Fleet
            } else {
                Reached::Granted
            },
            start: window.start,
            end: window.end,
            step_seconds: step.num_seconds(),
            buckets: parts.len(),
            last_partial: parts
                .last()
                .is_some_and(|last| last.end - last.start < step),
            previous: period.previous(end),
        }
    }
}

/// The time of a read in whole seconds. Plausible counts in these, so every source ends with one.
fn whole_second(now: DateTime<Utc>) -> DateTime<Utc> {
    now - TimeDelta::nanoseconds(now.timestamp_subsec_nanos().into())
}

/// The whole answer.
#[derive(Debug, Serialize)]
pub(crate) struct Dashboard {
    #[serde(flatten)]
    frame: Frame,
    sources: SourceStates,
    series: Vec<SeriesView>,
    /// `None` when they are left out, as [`Self::omitted`] then says.
    models: Option<Models>,
    projects: ProjectsView,
    operation_kinds: OperationKinds,
    machines: Vec<MachineView>,
    sites: Option<SitesView>,
    omitted: Vec<Omission>,
    items: ItemLists,
    now: Now,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reached {
    Fleet,
    /// The caller's node, those it has a grant to and their Projects.
    Granted,
}

#[derive(Debug, Serialize)]
struct SourceStates {
    metrics: SourceState,
    visitors: SourceState,
    failed_deploys: SourceState,
    failed_operations: SourceState,
    cancelled_tasks: SourceState,
    ai_limits: SourceState,
    restarts: SourceState,
    blockers: SourceState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Available,
    /// Some of it is a gap, which says why itself.
    Partial,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
struct SourceState {
    status: Availability,
    /// Why nothing is available, or for GitHub also why not all is.
    reason: Option<Gap>,
    /// How new what it says is.
    observed_at: Option<DateTime<Utc>>,
}

impl SourceState {
    const fn unavailable(reason: Gap) -> Self {
        Self {
            status: Availability::Unavailable,
            reason: Some(reason),
            observed_at: None,
        }
    }

    /// The state of a source observed at `at`, by whether each part of it has a value and whether that is all of it. A source
    /// without any part misses nothing.
    fn of_parts(parts: impl Iterator<Item = (bool, bool)>, at: Option<DateTime<Utc>>) -> Self {
        let (mut some, mut all) = (false, true);
        for (known, whole) in parts {
            some |= known;
            all &= whole;
        }
        let status = match (some, all) {
            (_, true) => Availability::Available,
            (true, false) => Availability::Partial,
            (false, false) => return Self::unavailable(Gap::Unavailable),
        };
        Self {
            status,
            reason: None,
            observed_at: at,
        }
    }

    fn of<T>(read: &Result<T, Gap>, at: DateTime<Utc>) -> Self {
        match read {
            Ok(_) => Self::of_parts(std::iter::empty(), Some(at)),
            Err(gap) => Self::unavailable(*gap),
        }
    }
}

/// One group of a metric.
#[derive(Debug, Serialize)]
struct SeriesView {
    metric: orbit_extension::dashboard::Metric,
    group: String,
    /// Whether the numbers are Prometheus', which extrapolates between scrapes, and not those of the Hub's own records.
    estimated: bool,
    current: Span,
    previous: Span,
    change: Option<Change>,
}

/// The numbers of one window.
#[derive(Debug, Serialize)]
struct Span {
    /// One for each bucket, oldest first. `None` was not observed, and is no zero.
    values: Vec<Option<f64>>,
    /// The number of the whole window and how much of it that covers.
    #[serde(flatten)]
    period: Count,
    /// The buckets that are not completely observed, those that follow each other for the same reasons together.
    incomplete: Vec<Incomplete>,
}

#[derive(Debug, Serialize)]
struct Incomplete {
    /// The place of the first bucket, from 0, and of the last one.
    first: usize,
    last: usize,
    coverage: Coverage,
    reasons: BTreeSet<Reason>,
}

impl Span {
    fn new<'a>(buckets: impl Iterator<Item = &'a Count>, period: Count) -> Self {
        let mut values = Vec::new();
        let mut incomplete: Vec<Incomplete> = Vec::new();
        for (at, bucket) in buckets.enumerate() {
            values.push(bucket.value);
            if bucket.coverage == Coverage::Complete {
                continue;
            }
            match incomplete.last_mut() {
                Some(run)
                    if run.last + 1 == at
                        && run.coverage == bucket.coverage
                        && run.reasons == bucket.reasons =>
                {
                    run.last = at;
                }
                _ => incomplete.push(Incomplete {
                    first: at,
                    last: at,
                    coverage: bucket.coverage,
                    reasons: bucket.reasons.clone(),
                }),
            }
        }
        Self {
            values,
            period,
            incomplete,
        }
    }
}

impl From<Series> for SeriesView {
    fn from(series: Series) -> Self {
        let buckets = series.buckets.iter().map(|bucket| &bucket.count);
        Self {
            metric: series.metric,
            group: series.group,
            estimated: true,
            current: Span::new(buckets, series.current),
            previous: Span::new(series.earlier.iter(), series.previous),
            change: series.change,
        }
    }
}

/// The Projects in which a task was completed or a production deploy succeeded, those with most first.
#[derive(Debug, Serialize)]
struct ProjectsView {
    found: Vec<ProjectView>,
    more: bool,
    /// Why the tasks, the deploys or both could not be read.
    reasons: BTreeSet<Reason>,
}

#[derive(Debug, Serialize)]
struct ProjectView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    completed_tasks: Compared,
    succeeded_deploys: Compared,
}

impl ProjectsView {
    /// `projects` by their `names`. One without a name was deleted since the node was asked, and is left out.
    fn new(projects: Projects, names: &HashMap<i64, String>) -> Self {
        let found = projects.found.into_iter().filter_map(|one| {
            Some(ProjectView {
                reference: Reference::Project(one.id),
                name: names.get(&one.id)?.clone(),
                completed_tasks: one.completed_tasks,
                succeeded_deploys: one.succeeded_deploys,
            })
        });
        Self {
            found: found.collect(),
            more: projects.more,
            reasons: projects.reasons,
        }
    }
}

/// How busy one machine was.
#[derive(Debug, Serialize)]
struct MachineView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    path: String,
    observed_at: Option<DateTime<Utc>>,
    cpu: SeriesView,
    memory: SeriesView,
}

#[derive(Debug, Serialize)]
struct SitesView {
    found: Vec<SiteView>,
    more: bool,
}

#[derive(Debug, Serialize)]
struct SiteView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    path: String,
    estimated: bool,
    current: VisitorsView,
    previous: VisitorsView,
}

/// The distinct visitors of one window, as the provider counted them.
#[derive(Debug, Serialize)]
struct VisitorsView {
    values: Option<Vec<u64>>,
    values_reason: Option<Gap>,
    /// The number of the whole window. A visitor of several buckets counts once.
    value: Option<u64>,
    value_reason: Option<Gap>,
}

impl From<Visitors> for VisitorsView {
    fn from(visitors: Visitors) -> Self {
        Self {
            values_reason: visitors.buckets.as_ref().err().copied(),
            values: visitors.buckets.ok(),
            value_reason: visitors.total.err(),
            value: visitors.total.ok(),
        }
    }
}

impl From<Site> for SiteView {
    fn from(site: Site) -> Self {
        Self {
            reference: Reference::Instance(site.instance_id),
            name: site.domain,
            path: format!("/api/v1/instances/{}/analytics/stats", site.instance_id),
            estimated: false,
            current: site.current.into(),
            previous: site.previous.into(),
        }
    }
}

/// What finished in the current window. A list is `None` when it could not be read, which says nothing about what is in it.
#[derive(Debug, Serialize)]
struct ItemLists {
    failed_deploys: Option<List>,
    failed_operations: Option<List>,
    cancelled_tasks: Option<List>,
}

#[derive(Debug, Serialize)]
struct List {
    found: Vec<Item>,
    more: bool,
    /// The read that lists all of them. It limits itself to what the caller reaches then.
    path: String,
}

impl List {
    fn new(items: Items, path: String) -> Self {
        Self {
            found: items.found,
            more: items.more,
            path,
        }
    }
}

/// What is true at the end of the window only, and has no history here.
#[derive(Debug, Serialize)]
struct Now {
    ai_limits: Option<Vec<AiProviderLimits>>,
    restarts: Vec<Restart>,
    blockers: Option<Blockers>,
    disks: Vec<DiskView>,
}

#[derive(Debug, Serialize)]
struct Restart {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    path: String,
    /// Whether installed updates wait for a restart of the machine. `None` without a report.
    required: Option<bool>,
    observed_at: Option<DateTime<Utc>>,
    online: bool,
}

/// The tasks that need a person, the one that waits longest first.
#[derive(Debug, Serialize)]
struct Blockers {
    count: u64,
    #[serde(flatten)]
    list: List,
}

#[derive(Debug, Serialize)]
struct DiskView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    #[serde(flatten)]
    disk: Disk,
}

/// What `caller` sees at `now`, in whole seconds.
pub(crate) async fn read(
    state: &AppState,
    host: &dyn Host,
    caller: &Caller,
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<Dashboard> {
    let asking = caller.into();
    let access = host.dashboard_access(&asking, Scope::Granted);
    let access = access.await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Access to a node is required.",
        )
    })?;
    let query = &Query {
        scope: Scope::Granted,
        epoch: access.epoch,
        reach: access.reach,
        end: whole_second(now),
        period,
    };
    let fleet = query.reach.fleet;
    let window = query.current();
    let span = &(window.start..window.end);
    let nodes: Vec<Uuid> = query.reach.machines.iter().map(|one| one.id).collect();
    let nodes = (!fleet).then_some(&*nodes);
    // The reach has the caller's own node. Being a node is not the grant that a read of its Instances needs.
    let granted = if fleet {
        None
    } else {
        Some(db::access::granted(caller.node_id).await?)
    };
    let granted = granted.as_deref();

    let metrics = laravel::resolve::<dyn MetricsSource>().await?;
    let analytics = laravel::resolve::<dyn VisitorsSource>().await?;
    let router = laravel::resolve::<dyn AiLimitsSource>().await?;
    let tasks = laravel::resolve::<dyn TaskItemsSource>().await?;
    let (reply, sites, limits, blockers, cancelled, deploys, operations, restarts) = tokio::join!(
        in_time(metrics.answer(host, query)),
        in_time(analytics.sites(host, query, granted)),
        for_fleet(fleet, router.limits(host, query.end)),
        for_fleet(fleet, tasks.blockers(host, NAMED_ITEMS)),
        for_fleet(fleet, tasks.cancelled(host, span.clone(), NAMED_ITEMS)),
        in_time(failed_deploys(span, granted)),
        in_time(failed_operations(span, nodes)),
        in_time(restarts(state, query)),
    );

    let (mut reply, mut names) = (reply, HashMap::new());
    if let Ok(reply) = &mut reply {
        let unread = || Projects::gap(query, Reason::Unavailable);
        // What the node did not say anything about could not be read.
        let projects = reply.projects.get_or_insert_with(unread);
        match project_names(projects).await {
            Ok(found) => names = found,
            Err(_) => *projects = unread(),
        }
        let unread = || OperationKinds::gap(query, Reason::Unavailable);
        reply.operation_kinds.get_or_insert_with(unread);
    }
    let metrics = metrics_state(&reply);
    let reply = reply.unwrap_or_else(|gap| Reply::gap(query, unanswered(gap)));
    let sources = SourceStates {
        metrics,
        visitors: visitors_state(&sites, query),
        failed_deploys: SourceState::of(&deploys, query.end),
        failed_operations: SourceState::of(&operations, query.end),
        cancelled_tasks: SourceState::of(&cancelled, query.end),
        ai_limits: match &limits {
            Ok(limits) => limits_state(limits),
            Err(gap) => SourceState::unavailable(*gap),
        },
        restarts: match &restarts {
            Ok(restarts) => {
                let known = restarts.iter().map(|one| one.required.is_some());
                let known = known.map(|known| (known, known));
                SourceState::of_parts(known, Some(query.end))
            }
            Err(gap) => SourceState::unavailable(*gap),
        },
        blockers: SourceState::of(&blockers, query.end),
    };

    let projects = reply.projects;
    let projects = projects.unwrap_or_else(|| Projects::gap(query, Reason::Unavailable));
    let projects = ProjectsView::new(projects, &names);
    let kinds = reply.operation_kinds;
    let kinds = kinds.unwrap_or_else(|| OperationKinds::gap(query, Reason::Unavailable));
    let named = query.reach.machines.iter().zip(reply.machines);
    let (mut machines, mut disks) = (Vec::new(), Vec::new());
    for (machine, used) in named {
        let reference = Reference::Node(machine.id);
        disks.push(DiskView {
            reference: reference.clone(),
            name: machine.name.clone(),
            disk: used.disk,
        });
        machines.push(MachineView {
            reference,
            name: machine.name.clone(),
            path: node_path(&machine.name),
            observed_at: used.newest_scrape,
            cpu: used.cpu.into(),
            memory: used.memory.into(),
        });
    }
    let finished = |path: &str| finished_path(path, span);
    Ok(Dashboard {
        frame: Frame::new(period, fleet, query.end),
        sources,
        series: reply.series.into_iter().map(SeriesView::from).collect(),
        models: reply.models,
        projects,
        operation_kinds: kinds,
        machines,
        sites: sites.ok().map(|sites| SitesView {
            found: sites.found.into_iter().map(SiteView::from).collect(),
            more: sites.more,
        }),
        omitted: reply.omitted,
        items: ItemLists {
            failed_deploys: deploys
                .ok()
                .map(|items| List::new(items, finished("deployments?status=failed"))),
            failed_operations: operations
                .ok()
                .map(|items| List::new(items, finished("operations?status=failed"))),
            cancelled_tasks: cancelled
                .ok()
                .map(|items| List::new(items, finished("tasks?view=summary&status=cancelled"))),
        },
        now: Now {
            ai_limits: limits.ok().map(|limits| limits.providers),
            restarts: restarts.unwrap_or_default(),
            blockers: blockers.ok().map(|(items, count)| Blockers {
                count,
                list: List::new(
                    items,
                    "/api/v1/tasks?view=summary&needs_attention=true".into(),
                ),
            }),
            disks,
        },
    })
}

async fn in_time<T>(read: impl Future<Output = Result<T, Gap>>) -> Result<T, Gap> {
    let read = tokio::time::timeout(BUDGET, read).await;
    read.unwrap_or(Err(Gap::TimedOut))
}

/// What only a caller with access to the whole fleet is told. For any other the source is not even asked.
async fn for_fleet<T>(fleet: bool, read: impl Future<Output = Result<T, Gap>>) -> Result<T, Gap> {
    if fleet {
        in_time(read).await
    } else {
        Err(Gap::FleetAccessRequired)
    }
}

fn metrics_state(reply: &Result<Reply, Gap>) -> SourceState {
    let reply = match reply {
        Ok(reply) => reply,
        Err(gap) => return SourceState::unavailable(*gap),
    };
    let numbers = reply.counts().map(number);
    // Models that were read have their own counts, also when some have no past.
    let unread = reply.models.iter().filter(|all| !all.reasons.is_empty());
    // So have the Projects and the kinds of Operations.
    let projects = reply.projects.iter().map(|all| &all.reasons);
    let kinds = reply.operation_kinds.iter().map(|all| &all.reasons);
    let missed = projects.chain(kinds).filter(|reasons| !reasons.is_empty());
    let unread = unread.map(|_| (false, false));
    let unread = unread.chain(missed.map(|_| (false, false)));
    let disks = reply.machines.iter().map(|one| one.disk.fullest.is_some());
    let disks = disks.map(|known| (known, known));
    // The counters are one target, and each machine is another.
    let scrapes = reply.machines.iter().map(|one| one.newest_scrape);
    let newest = scrapes.chain([reply.newest_scrape]).flatten().max();
    answered(numbers.chain(unread).chain(disks), reply.counts(), newest)
}

/// Whether `one` has a value, and whether that is all of it.
fn number(one: &Count) -> (bool, bool) {
    // That nothing finished, so that nothing took any time, is all there is to know. So is that a server does not tell it.
    let all = [Reason::NoEvents, Reason::NotTold];
    let nothing = all.iter().any(|only| one.reasons.iter().eq([only]));
    let whole = one.coverage == Coverage::Complete || nothing;
    (one.value.is_some() || nothing, whole)
}

/// The state of Metrics when it answered with these `parts`, whose numbers are `counts`, and was scraped last at `newest`.
fn answered<'a>(
    parts: impl Iterator<Item = (bool, bool)>,
    mut counts: impl Iterator<Item = &'a Count>,
    newest: Option<DateTime<Utc>>,
) -> SourceState {
    let state = SourceState::of_parts(parts, newest);
    if state.status != Availability::Unavailable {
        return state;
    }
    // It answered, and has no number. When it last scraped can still be known.
    let reason = if counts.all(|one| one.reasons.contains(&Reason::TimedOut)) {
        Gap::TimedOut
    } else {
        Gap::Unavailable
    };
    SourceState {
        observed_at: newest,
        ..SourceState::unavailable(reason)
    }
}

/// Why each bucket is a gap when Metrics could not be asked because of `gap`.
fn unanswered(gap: Gap) -> Reason {
    if gap == Gap::TimedOut {
        Reason::TimedOut
    } else {
        Reason::Unavailable
    }
}

/// Buckets that the provider cannot count for the period are not missing: no read could have them.
fn visitors_state(sites: &Result<Sites, Gap>, query: &Query) -> SourceState {
    let sites = match sites {
        Ok(sites) => &sites.found,
        Err(gap) => return SourceState::unavailable(*gap),
    };
    let windows = sites
        .iter()
        .flat_map(|site| [&site.current, &site.previous]);
    let gaps = windows.flat_map(|one| [one.total.as_ref().err(), one.buckets.as_ref().err()]);
    let gaps: Vec<_> = gaps
        .filter(|gap| *gap != Some(&Gap::UnsupportedGranularity))
        .collect();
    let known = gaps.iter().map(|gap| (gap.is_none(), gap.is_none()));
    let state = SourceState::of_parts(known, Some(query.end));
    // When nothing is known for one reason, that is the reason.
    let reasons: BTreeSet<_> = gaps.iter().copied().flatten().collect();
    match (state.status, reasons.first()) {
        (Availability::Unavailable, Some(&&reason)) if reasons.len() == 1 => {
            SourceState::unavailable(reason)
        }
        _ => state,
    }
}

/// A provider is only partly known while an active account does not report every limit.
fn limits_state(limits: &AiLimits) -> SourceState {
    let providers = limits.providers.iter().map(|provider| {
        let mut windows = provider.windows.iter();
        let unused = provider.active_accounts == 0;
        let known = unused || !provider.windows.is_empty();
        let whole = windows.all(|window| window.covered_accounts == window.total_accounts);
        (known, known && whole)
    });
    // The collection took place, also when none of its limits still holds.
    SourceState {
        observed_at: Some(limits.collected_at),
        ..SourceState::of_parts(providers, None)
    }
}

fn unread(error: &laravel::Error) -> Gap {
    tracing::error!(%error, "Could not read the records of the Dashboard");
    Gap::Unavailable
}

/// What the Hub calls each of `projects` that it still has.
async fn project_names(projects: &Projects) -> Result<HashMap<i64, String>, Gap> {
    let ids: Vec<_> = projects.found.iter().map(|one| one.id).collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let found = db::projects::get_projects_by_id(&ids).await;
    let found = found.map_err(|error| unread(&error))?.into_iter();
    Ok(found.map(|one| (one.id, one.name)).collect())
}

/// The first of `items`, which has one more than are shown when there are more.
fn first(mut items: Vec<Item>) -> Items {
    let more = items.len() > NAMED_ITEMS;
    items.truncate(NAMED_ITEMS);
    Items { found: items, more }
}

async fn failed_deploys(span: &Range<DateTime<Utc>>, nodes: Option<&[Uuid]>) -> Result<Items, Gap> {
    let filter = ProductionFilter {
        succeeded: false,
        window: span.clone(),
        nodes,
        after: None,
    };
    let rows = db::deployments::finished_production(&filter, NAMED_ITEMS + 1).await;
    let rows = rows.map_err(|error| unread(&error))?.into_iter();
    let items = rows.map(|(_, deploy)| Item {
        reference: Reference::Deployment(deploy.id),
        name: deploy.instance,
        place: Some(deploy.project),
        status: deploy.status,
        code: deploy.error_code,
        at: deploy.finished_at,
        path: Some(format!("/api/v1/deployments/{}", deploy.id)),
    });
    Ok(first(items.collect()))
}

async fn failed_operations(
    span: &Range<DateTime<Utc>>,
    nodes: Option<&[Uuid]>,
) -> Result<Items, Gap> {
    let filter = FinishedFilter {
        status: Status::Failed,
        window: span.clone(),
        nodes,
        node: None,
        kind: None,
        after: None,
    };
    let rows = db::finished_operations(&filter, NAMED_ITEMS + 1).await;
    let rows = rows.map_err(|error| unread(&error))?.into_iter();
    let items = rows.map(|(_, op)| Item {
        reference: Reference::Operation(op.id),
        name: op.kind,
        place: Some(op.node),
        status: op.status.as_str().into(),
        code: op.error_code,
        at: op.finished_at.unwrap_or(op.created_at),
        // Reading one whole needs Hub access, as it holds what it was given and what it answered.
        path: nodes
            .is_none()
            .then(|| format!("/api/v1/operations/{}", op.id)),
    });
    Ok(first(items.collect()))
}

/// Whether each machine with an agent waits for a restart, as it last reported.
async fn restarts(state: &AppState, query: &Query) -> Result<Vec<Restart>, Gap> {
    let agents = db::nodes_with_agent().await;
    let agents = agents.map_err(|error| unread(&error))?;
    let machines = query.reach.machines.iter();
    let machines = machines.filter(|machine| agents.contains(&machine.id));
    let restarts = machines.map(|machine| {
        let report = state.node_states.newest(&machine.name);
        Restart {
            reference: Reference::Node(machine.id),
            name: machine.name.clone(),
            path: node_path(&machine.name),
            required: report.as_ref().map(|(report, _)| report.reboot_required),
            observed_at: report.map(|(_, at)| at),
            online: state.presence.is_online(&machine.name),
        }
    });
    Ok(restarts.collect())
}

fn node_path(name: &str) -> String {
    format!("/api/v1/nodes/{name}")
}

/// The list read `path` of what finished in `span`.
fn finished_path(path: &str, span: &Range<DateTime<Utc>>) -> String {
    let [from, before] =
        [span.start, span.end].map(|at| at.to_rfc3339_opts(SecondsFormat::AutoSi, true));
    format!("/api/v1/{path}&finished_from={from}&finished_before={before}")
}

#[cfg(test)]
pub(crate) mod tests {
    use orbit_extension::{dashboard::ProjectResults, insights::AiWindow};
    use serde_json::Value;

    use super::{
        AiLimits, AiProviderLimits, Availability, BTreeSet, Change, Compared, Count, DateTime,
        HashMap, NAMED_ITEMS, Projects, ProjectsView, Reference, Utc, limits_state,
    };

    /// Fails unless `data` is what `docs/openapi.json` says that the Dashboard is: every field is documented and none is missing.
    pub(crate) fn assert_documented(data: &Value) {
        assert_fits("InsightsDashboard", data);
    }

    /// As [`assert_documented`], for what the document calls `name`.
    pub(crate) fn assert_fits(name: &str, data: &Value) {
        let document: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        let schemas = &document["components"]["schemas"];
        if let Err(fault) = fits(schemas, &schemas[name], data) {
            panic!("{name} is not as documented: {fault}\n{data:#}");
        }
    }

    /// Whether `value` fits `schema`, in the few words that the Dashboard's schemas use.
    fn fits(schemas: &Value, schema: &Value, value: &Value) -> Result<(), String> {
        if let Some(name) = schema["$ref"].as_str() {
            let name = name.rsplit('/').next().unwrap();
            assert!(schemas[name].is_object(), "no schema {name}");
            return fits(schemas, &schemas[name], value)
                .map_err(|fault| format!("{name}: {fault}"));
        }
        if let Some(choices) = schema["oneOf"].as_array() {
            let faults: Vec<_> = choices
                .iter()
                .filter_map(|choice| fits(schemas, choice, value).err())
                .collect();
            return if faults.len() + 1 == choices.len() {
                Ok(())
            } else {
                Err(format!("fits not exactly one of its choices: {faults:?}"))
            };
        }
        let is = |kind: &str| match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => panic!("unknown type {kind}"),
        };
        let kinds = match &schema["type"] {
            Value::Null => true,
            Value::String(kind) => is(kind),
            kinds => kinds
                .as_array()
                .unwrap()
                .iter()
                .any(|kind| is(kind.as_str().unwrap())),
        };
        let listed = schema["enum"]
            .as_array()
            .is_none_or(|all| all.contains(value));
        let constant = schema.get("const").is_none_or(|only| only == value);
        let time = schema["format"] != "date-time"
            || value
                .as_str()
                .is_none_or(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok());
        if !(kinds && listed && constant && time) {
            return Err(format!("{value} is not {schema}"));
        }
        for item in value.as_array().into_iter().flatten() {
            fits(schemas, &schema["items"], item)?;
        }
        if let Some(fields) = value.as_object() {
            for name in schema["required"].as_array().into_iter().flatten() {
                let name = name.as_str().unwrap();
                if !fields.contains_key(name) {
                    return Err(format!("{name} is missing"));
                }
            }
            for (name, field) in fields {
                let own = &schema["properties"][name];
                if own.is_null() {
                    return Err(format!("{name} is not documented"));
                }
                fits(schemas, own, field).map_err(|fault| format!("{name}: {fault}"))?;
            }
        }
        Ok(())
    }

    /// A Project that was deleted while the node answered has no name, and is left out without a trace.
    #[test]
    fn a_project_without_a_name_is_left_out() {
        let count = || Count::new(Some(3.0), BTreeSet::new());
        let both = || Compared {
            current: count(),
            previous: count(),
            change: Change::between(&count(), &count()),
        };
        let found = [7, 8].map(|id| ProjectResults {
            id,
            completed_tasks: both(),
            succeeded_deploys: both(),
        });
        let projects = Projects {
            found: found.into(),
            ..Projects::default()
        };
        let shown = ProjectsView::new(projects, &HashMap::from([(8, "Shop".to_owned())]));
        let shown = serde_json::to_value(shown).unwrap();
        let [one] = &**shown["found"].as_array().unwrap() else {
            panic!("{shown}")
        };
        assert_eq!(one["ref"], serde_json::json!({"type": "project", "id": 8}));
        assert_eq!(
            (&one["name"], &shown["more"]),
            (&"Shop".into(), &false.into())
        );
    }

    /// Limits that all started again since are not known now. When they were collected still is.
    #[test]
    fn limits_that_no_account_reports_keep_the_time_of_the_collection() {
        let collected_at = "2026-12-30T10:40:00Z".parse().unwrap();
        let window = |covered_accounts| AiWindow {
            id: "5h".into(),
            used_percent: 10.0,
            resets_at: None,
            covered_accounts,
            total_accounts: 2,
        };
        for (providers, status) in [
            (vec![vec![window(2)]], Availability::Available),
            (vec![vec![window(1)]], Availability::Partial),
            (vec![vec![window(2)], vec![]], Availability::Partial),
            (vec![vec![]], Availability::Unavailable),
        ] {
            let providers = providers.into_iter().map(|windows| AiProviderLimits {
                reference: Reference::AiProvider("claude".into()),
                name: "Claude".into(),
                active_accounts: 2,
                disabled_accounts: 0,
                windows,
                path: String::new(),
            });
            let state = limits_state(&AiLimits {
                collected_at,
                providers: providers.collect(),
            });
            assert_eq!(state.status, status);
            assert_eq!(state.observed_at, Some(collected_at), "{status:?}");
            assert_eq!(state.reason.is_some(), status == Availability::Unavailable);
        }
    }

    #[test]
    fn the_wire_sample_is_the_one_in_the_docs_and_fits_the_schema() {
        let sample = include_str!("../../../../contracts/insights-dashboard.json");
        let page = include_str!("../../../../docs/api/insights/dashboard.mdx");
        assert!(page.contains(&format!("```json\n{sample}```")));
        let sample: Value = serde_json::from_str(sample).unwrap();
        assert_documented(&sample["data"]);
        // The document that the Hub serves has the same one.
        let document: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        let read = &document["paths"]["/api/v1/insights/dashboard"]["get"];
        let answer = &read["responses"]["200"]["content"]["application/json"];
        assert_eq!(answer["examples"]["granted"]["value"], sample);
    }

    /// The states, times and lists of the sample are ones that a read can give for the numbers it shows.
    #[test]
    fn the_wire_sample_keeps_the_rules_of_its_sources() {
        let sample = include_str!("../../../../contracts/insights-dashboard.json");
        let sample: Value = serde_json::from_str(sample).unwrap();
        let data = &sample["data"];
        let at = |time: &Value| -> DateTime<Utc> { time.as_str().unwrap().parse().unwrap() };
        let state = |name: &str, partial: bool, observed: DateTime<Utc>| {
            let source = &data["sources"][name];
            let status = if partial { "partial" } else { "available" };
            assert_eq!(source["status"], status, "{name}");
            assert_eq!(source["reason"], Value::Null, "{name}");
            assert_eq!(at(&source["observed_at"]), observed, "{name}");
        };
        let end = at(&data["end"]);

        // As new as the newest scrape it shows. The one of the counters is not in it, so it can be no newer than the machines'.
        let machines = data["machines"].as_array().unwrap();
        let scrapes = machines.iter().map(|one| &one["observed_at"]);
        let newest = scrapes.filter(|time| !time.is_null()).map(at).max();
        let used = machines
            .iter()
            .flat_map(|one| [&one["cpu"], &one["memory"]]);
        let mut spans = data["series"]
            .as_array()
            .unwrap()
            .iter()
            .chain(used)
            .flat_map(|series| [&series["current"], &series["previous"]]);
        let gaps = spans.any(|span| {
            span["coverage"] != "complete" || !span["incomplete"].as_array().unwrap().is_empty()
        });
        state("metrics", gaps, newest.unwrap());

        let sites = data["sites"]["found"].as_array().unwrap();
        let mut windows = sites
            .iter()
            .flat_map(|site| [&site["current"], &site["previous"]]);
        let gaps = windows.any(|window| {
            [&window["value_reason"], &window["values_reason"]]
                .iter()
                .any(|reason| !reason.is_null() && *reason != "unsupported_granularity")
        });
        state("visitors", gaps, end);

        let restarts = data["now"]["restarts"].as_array().unwrap();
        let unknown = restarts.iter().any(|one| one["required"].is_null());
        state("restarts", unknown, end);

        for name in ["failed_deploys", "failed_operations"] {
            state(name, false, end);
            let list = &data["items"][name];
            let found = list["found"].as_array().unwrap();
            let times: Vec<_> = found.iter().map(|item| at(&item["at"])).collect();
            assert!(times.is_sorted_by(|one, next| one >= next), "{name}");
            let start = at(&data["start"]);
            assert!(
                times.iter().all(|time| (start..end).contains(time)),
                "{name}"
            );
            // There are more only when the list is full.
            let full = found.len() == NAMED_ITEMS;
            assert!(
                full || list["more"] == false,
                "{name} is not full, and has more"
            );
        }

        // The caller has no Hub access, so what needs it is not there.
        assert_eq!(data["scope"], "granted");
        for (name, value) in [
            ("ai_limits", &data["now"]["ai_limits"]),
            ("blockers", &data["now"]["blockers"]),
            ("cancelled_tasks", &data["items"]["cancelled_tasks"]),
        ] {
            let refused = serde_json::json!({"status": "unavailable", "reason": "fleet_access_required", "observed_at": null});
            assert_eq!(data["sources"][name], refused, "{name}");
            assert_eq!(value, &Value::Null, "{name}");
        }
    }
}
