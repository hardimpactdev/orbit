//! What the extensions tell the Hub's Dashboard read (`GET /api/v1/insights/dashboard`), each about its own records. Metrics tells
//! the reads of the requests to Routes, of the commands, of the runs of schedules and of the database servers
//! (`GET /api/v1/insights/{routes,activity,schedules,databases}`) too. Tasks tells the read of pull requests
//! (`GET /api/v1/insights/pull-requests`) where the time of its own goes.
//!
//! The Hub resolves once what the caller reaches and asks every source the same [`Query`], so all of them have one time anchor
//! and one scope. A source that has nothing to say answers with a [`Gap`]: never with a zero, and never with the text of an
//! upstream error, which could hold a secret.

use std::ops::Range;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::Serialize;
use uuid::Uuid;

use crate::{
    Host,
    dashboard::{Query, Reply, Window, databases, processes, routes, runs},
};

/// How many named items a list of the Dashboard has.
pub const NAMED_ITEMS: usize = 5;

/// The half-open span that a list read limits itself to by when its records finished, from its `finished_from` and
/// `finished_before`. None without either.
///
/// # Errors
/// The parameter that is wrong and what it has to be.
pub fn finished_window(
    from: Option<&str>,
    before: Option<&str>,
) -> Result<Option<Range<DateTime<Utc>>>, (&'static str, &'static str)> {
    let read = |name, text: Option<&str>| {
        let text = text.ok_or((name, "is required with the other end of the span"))?;
        DateTime::parse_from_rfc3339(text)
            .map(|at| at.with_timezone(&Utc))
            .map_err(|_| (name, "must be an RFC 3339 time"))
    };
    if from.is_none() && before.is_none() {
        return Ok(None);
    }
    let window = read("finished_from", from)?..read("finished_before", before)?;
    if window.is_empty() {
        return Err(("finished_before", "must be after finished_from"));
    }
    Ok(Some(window))
}

/// A place in the records that finished in a span, the last one first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedPlace {
    /// When that record finished, exactly as the Hub stored it. It sorts as text.
    pub at: String,
    /// Its ID, which orders the records that finished at the same time.
    pub id: String,
}

impl FinishedPlace {
    /// What a cursor holds.
    #[must_use]
    pub fn position(&self) -> String {
        format!("{}|{}", self.at, self.id)
    }

    /// The place that `position` names, if it is one in `window`: a cursor leads to nothing outside the span it is sent with.
    #[must_use]
    pub fn parse(position: &str, window: &Range<DateTime<Utc>>) -> Option<Self> {
        let (at, id) = position.split_once('|')?;
        let time = DateTime::parse_from_str(at, "%F %T%.f%:z").ok()?;
        window.contains(&time.with_timezone(&Utc)).then(|| Self {
            at: at.to_owned(),
            id: id.to_owned(),
        })
    }
}

/// Why a source, or a part of what it says, has no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "each one is documented on the wire"
)]
pub enum Gap {
    /// The extension is switched off.
    Disabled,
    /// The extension is on, and was not set up.
    NotConfigured,
    /// The value is about the whole fleet, and the caller has no access to that.
    FleetAccessRequired,
    /// The source did not answer in time.
    TimedOut,
    /// The source gave no answer that can be read.
    Unavailable,
    /// The site is recorded, and nothing sends its visits: its tracking Route is gone or not active.
    Unbound,
    /// No key for the provider is stored.
    KeyMissing,
    /// The provider denied access with the stored key.
    Unauthorized,
    /// The provider has no such site.
    SiteMissing,
    /// The provider refused the request, or GitHub the access to a repository.
    Refused,
    /// The provider cannot count in the buckets of the period, as they are too long for its hours, or begin at other times than
    /// its hours or days do. Distinct visitors of smaller buckets do not add up to those of a larger one.
    UnsupportedGranularity,
    /// GitHub's rate limit pauses the reads of a repository.
    RateLimited,
}

/// A record that an item of the Dashboard is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
#[expect(
    clippy::exhaustive_enums,
    reason = "each one is documented on the wire"
)]
pub enum Reference {
    /// A Project, by its ID.
    Project(i64),
    /// A task, by its ID.
    Task(i64),
    /// An Operation, by its ID.
    Operation(Uuid),
    /// A deploy or rollback of an Instance, by its ID.
    Deployment(i64),
    /// An Instance, by its ID.
    Instance(i64),
    /// A node, by the ID that it keeps under any name.
    Node(Uuid),
    /// The name that the AI Router's provider reads take.
    AiProvider(String),
    /// A Route, by its ID.
    Route(i64),
    /// A Schedule on a node or in an Instance, by its ID.
    Schedule(Uuid),
    /// A Project schedule whose runs the Hub starts, by its ID.
    ProjectSchedule(Uuid),
    /// A managed database server, by its ID.
    DatabaseServer(i64),
    /// A database on one, by the ID of its connection.
    Database(i64),
    /// A Process, by its ID.
    Process(i64),
}

/// One named record, without its bodies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    /// The record.
    #[serde(rename = "ref")]
    pub reference: Reference,
    /// What it is called.
    pub name: String,
    /// Where it belongs: the slug of its Project, or the name of its node.
    pub place: Option<String>,
    /// Its status, as its own read shows it.
    pub status: String,
    /// The code of what went wrong. Never a stored message.
    pub code: Option<String>,
    /// When it finished, or since when it stands.
    pub at: DateTime<Utc>,
    /// Where the record is read, which checks access again. `None` when the caller may see that it exists and not open it.
    pub path: Option<String>,
}

/// The first of some records, in a fixed order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Items {
    /// At most as many as were asked for.
    pub found: Vec<Item>,
    /// Whether there are more.
    pub more: bool,
}

/// Metrics' part: the counted series and the machines.
pub trait MetricsSource: Send + Sync + 'static {
    /// The answer of the node that Metrics runs on, as it is. What could not be read is a gap in it.
    ///
    /// # Errors
    /// A [`Gap`] when that node cannot be asked at all.
    fn answer<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a Query,
    ) -> BoxFuture<'a, Result<Reply, Gap>>;

    /// As [`Self::answer`], about the requests to some Routes.
    ///
    /// # Errors
    /// A [`Gap`] when that node cannot be asked at all.
    fn routes<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a routes::Query,
    ) -> BoxFuture<'a, Result<routes::Reply, Gap>>;

    /// As [`Self::answer`], about the commands or the runs of schedules.
    ///
    /// # Errors
    /// A [`Gap`] when that node cannot be asked at all.
    fn runs<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a runs::Query,
    ) -> BoxFuture<'a, Result<runs::Reply, Gap>>;

    /// As [`Self::answer`], about the connections and slow queries of the database servers.
    ///
    /// # Errors
    /// A [`Gap`] when that node cannot be asked at all.
    fn databases<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a databases::Query,
    ) -> BoxFuture<'a, Result<databases::Reply, Gap>>;

    /// As [`Self::answer`], about some Processes over time.
    ///
    /// # Errors
    /// A [`Gap`] when that node cannot be asked at all.
    fn processes<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a processes::Query,
    ) -> BoxFuture<'a, Result<processes::Reply, Gap>>;
}

/// The distinct visitors of a site in one window. Each number is the provider's own: a visitor who comes back counts once in
/// each bucket and once in the total, so the total is not the sum of the buckets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visitors {
    /// The number of the whole window.
    pub total: Result<u64, Gap>,
    /// One number for each bucket of the window.
    pub buckets: Result<Vec<u64>, Gap>,
}

/// One tracked site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// The Instance that serves it.
    pub instance_id: i64,
    /// What the provider calls it.
    pub domain: String,
    /// Its visitors in the current window.
    pub current: Visitors,
    /// Its visitors in the previous one.
    pub previous: Visitors,
}

/// The tracked sites that a caller may read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sites {
    /// By domain.
    pub found: Vec<Site>,
    /// Whether there are more than one answer takes.
    pub more: bool,
}

/// Analytics' part: how many distinct visitors each site had.
pub trait VisitorsSource: Send + Sync + 'static {
    /// The sites of the Instances that are only on `nodes`, by domain, or all of them for `None`. These are the nodes whose
    /// Instances the caller may read, and not all that [`Query::reach`] holds. One that could not be read is there with its
    /// reason.
    ///
    /// # Errors
    /// A [`Gap`] when not even the sites are known.
    fn sites<'a>(
        &'a self,
        host: &'a dyn Host,
        query: &'a Query,
        nodes: Option<&'a [Uuid]>,
    ) -> BoxFuture<'a, Result<Sites, Gap>>;
}

/// One limit of a provider, over the active accounts that report it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AiWindow {
    /// What the provider calls it, such as `5h`.
    pub id: String,
    /// The mean over the accounts that report it, from 0 to 100.
    pub used_percent: f64,
    /// When the first of them starts again.
    pub resets_at: Option<DateTime<Utc>>,
    /// How many active accounts report it.
    pub covered_accounts: usize,
    /// How many active accounts there are.
    pub total_accounts: usize,
}

/// The current limits of one AI provider.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AiProviderLimits {
    /// The provider.
    #[serde(rename = "ref")]
    pub reference: Reference,
    /// Its name for people.
    pub name: String,
    /// How many of its accounts are in use.
    pub active_accounts: usize,
    /// How many are switched off.
    pub disabled_accounts: usize,
    /// Empty when no active account reports a limit, which says nothing about what is left.
    pub windows: Vec<AiWindow>,
    /// Where the provider is read.
    pub path: String,
}

/// The limits that the AI Router last collected.
#[derive(Debug, Clone, PartialEq)]
pub struct AiLimits {
    /// When they were collected.
    pub collected_at: DateTime<Utc>,
    /// Every provider with an account.
    pub providers: Vec<AiProviderLimits>,
}

/// The AI Router's part. It names no account.
pub trait AiLimitsSource: Send + Sync + 'static {
    /// The limits that still hold at `now`: a window that started again since the collection is left out.
    ///
    /// # Errors
    /// A [`Gap`] without a collection that can be read.
    fn limits<'a>(
        &'a self,
        host: &'a dyn Host,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, Result<AiLimits, Gap>>;
}

/// Tasks' part. It is about every Project, so only a caller with access to the whole fleet may be told.
pub trait TaskItemsSource: Send + Sync + 'static {
    /// The top-level tasks that need a person now, the one that waits longest first, and how many there are.
    ///
    /// # Errors
    /// A [`Gap`] when Tasks is off or cannot be read.
    fn blockers<'a>(
        &'a self,
        host: &'a dyn Host,
        limit: usize,
    ) -> BoxFuture<'a, Result<(Items, u64), Gap>>;

    /// The top-level tasks cancelled in the half-open `window`, the newest first.
    ///
    /// # Errors
    /// A [`Gap`] when Tasks is off or cannot be read.
    fn cancelled<'a>(
        &'a self,
        host: &'a dyn Host,
        window: Range<DateTime<Utc>>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Items, Gap>>;
}

/// Where the time of the pull requests that tasks published went, of those merged in one window: medians in milliseconds by nearest
/// rank, as `task-insights` has them. None without a merged one whose times are recorded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PullRequestWaits {
    /// From the first publication to the latest time that it was ready for review.
    pub review: Option<i64>,
    /// From then to the latest admission to the merge queue.
    pub ready_to_enqueue: Option<i64>,
    /// From then to the merge.
    pub queue: Option<i64>,
}

/// A name that a repository had on GitHub, as `owner/name`. Another repository can have it at other times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryName {
    /// In any case, as GitHub takes it.
    pub name: String,
    /// When it took the name over from another one. None when no other is known to have had it before.
    pub from: Option<DateTime<Utc>>,
    /// When another one took it over.
    pub until: Option<DateTime<Utc>>,
}

/// A connected repository whose pull requests count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectedRepository {
    /// The Project that has it.
    pub project: i64,
    /// Since when. What was merged before does not count.
    pub since: DateTime<Utc>,
    /// Every name that it had. A Project can have had another repository, whose pull requests do not count.
    pub names: Vec<RepositoryName>,
}

/// Tasks' part of the read of pull requests over time.
pub trait PullRequestWaitsSource: Send + Sync + 'static {
    /// The waits of the top-level tasks merged in each of `windows`, whose pull requests are in `repositories`.
    ///
    /// # Errors
    /// A [`Gap`] when Tasks is off or cannot be read.
    fn waits<'a>(
        &'a self,
        host: &'a dyn Host,
        repositories: &'a [ConnectedRepository],
        windows: [Window; 2],
    ) -> BoxFuture<'a, Result<[PullRequestWaits; 2], Gap>>;
}
