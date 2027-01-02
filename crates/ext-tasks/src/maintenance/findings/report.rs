//! The findings of one place as the reads of a Project, an Instance and a Tool show them. Each has only those of the place that its
//! caller asked for and may read.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

use futures::future::BoxFuture;
use laravel::db::Row;
use orbit_extension::{Host, HostResult, advisory_findings::AdvisoryFindings};
use orbit_proto::advisories::{Record, Severity};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    database_error, decode, encode,
    exposure::{Exposure, Reason},
    place::{self, Component, Place},
    sql,
};
use crate::{
    SLUG,
    maintenance::{dependencies::Standing, observe::deployed},
};

/// The most findings in one answer.
const LIMIT: usize = 200;
/// The most changes of one finding in an answer.
const CHANGES: usize = 50;

#[derive(Debug, Serialize)]
pub(in super::super) struct Findings {
    state: State,
    /// When the place was last matched.
    matched_at: Option<String>,
    open: usize,
    closed: usize,
    /// How many of the observed packages nothing could be compared with. None of them counts as clean. `None` before the first match.
    uncovered: Option<usize>,
    /// The open ones first, and among them those that are known to be exploited and the latest. At most [`LIMIT`].
    items: Vec<Item>,
}

/// What the findings of a place are worth now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// The last match was of what is recorded now, which is confirmed, in current catalogs.
    Current,
    /// Any of that is missing. The findings are what was known last, and none is closed.
    Stale,
    /// It was never matched, or is a Tool whose version or release nothing can be compared with.
    Unknown,
}

#[derive(Debug, Serialize)]
struct Item {
    id: i64,
    /// Every ID and explicit alias of the advisory.
    ids: BTreeSet<String>,
    status: &'static str,
    first_seen_at: String,
    last_seen_at: String,
    closed_at: Option<String>,
    closed_reason: Option<String>,
    components: Vec<Component>,
    /// The preferred one of `advisories`.
    severity: Option<Severity>,
    advisories: Vec<Published>,
    evidence: Value,
    /// `None` for one that is closed.
    exposure: Option<Exposure>,
    /// The latest first.
    changes: Vec<Value>,
}

/// What one published record says of one of the packages.
#[derive(Debug, Serialize)]
struct Published {
    id: String,
    package: String,
    #[serde(flatten)]
    record: Record,
}

pub(in super::super) async fn of_project(
    host: &dyn Host,
    project: i64,
    standing: Standing,
) -> HostResult<Findings> {
    let place = Place::Project(project);
    of(host, &place, standing, None, |_| {
        Exposure::unconfirmed(Reason::LockfileOnly)
    })
    .await
}

pub(in super::super) async fn of_instance(
    host: &dyn Host,
    instance: i64,
    standing: Standing,
) -> HostResult<Findings> {
    let recorded = deployed::evidence(host, instance).await?;
    let reach = host.instance_reach(instance).await?.unwrap_or_default();
    let place = Place::Instance(instance);
    of(host, &place, standing, None, |item| {
        let deployment = item.evidence["observation"]["deployment_id"].as_i64();
        Exposure::of_instance(&item.components, deployment, &reach, recorded.as_ref())
    })
    .await
}

/// Gives the core API the findings of one package of a node.
pub(crate) struct OfTools;

impl AdvisoryFindings for OfTools {
    fn of_tool<'a>(
        &'a self,
        host: &'a dyn Host,
        tool_id: i64,
    ) -> BoxFuture<'a, HostResult<Option<Value>>> {
        Box::pin(async move {
            if !host.extension_enabled(SLUG).await? {
                return Ok(None);
            }
            let Some(package) = host.observed_package(tool_id).await? else {
                return Ok(Some(json!(Findings::none())));
            };
            let place = Place::Node(package.node_id);
            let found = of(host, &place, Standing::Confirmed, Some(tool_id), |_| {
                Exposure::unconfirmed(Reason::UnlinkedPackage)
            })
            .await?;
            Ok(Some(json!(found)))
        })
    }
}

impl Findings {
    fn none() -> Self {
        Self {
            state: State::Unknown,
            matched_at: None,
            open: 0,
            closed: 0,
            uncovered: None,
            items: Vec::new(),
        }
    }
}

struct Stored {
    advisory: i64,
    item: Item,
}

impl Stored {
    fn read(row: &Row) -> HostResult<Self> {
        let text = |column: usize| row.try_get::<String>(column).map_err(database_error);
        let option = |column| {
            row.try_get::<Option<String>>(column)
                .map_err(database_error)
        };
        let closed_at = option(6)?;
        Ok(Self {
            advisory: row.try_get(1).map_err(database_error)?,
            item: Item {
                id: row.try_get(0).map_err(database_error)?,
                ids: BTreeSet::new(),
                status: if closed_at.is_some() {
                    "closed"
                } else {
                    "open"
                },
                components: decode(&text(2)?)?,
                evidence: decode(&text(3)?)?,
                first_seen_at: text(4)?,
                last_seen_at: text(5)?,
                closed_at,
                closed_reason: option(7)?,
                severity: None,
                advisories: Vec::new(),
                exposure: None,
                changes: Vec::new(),
            },
        })
    }

    /// The packages that the records are about.
    fn packages(&self) -> BTreeSet<String> {
        let components = self.item.components.iter();
        components.filter_map(Component::package).collect()
    }

    /// Whether the record `id` is one of those that affect it, or last did.
    fn is_affected_by(&self, id: &str) -> bool {
        let mut components = self.item.components.iter();
        components.any(|one| one.advisories.contains_key(id))
    }
}

/// The findings of `place`, or those of them that name the package `tool`.
async fn of(
    host: &dyn Host,
    place: &Place,
    standing: Standing,
    tool: Option<i64>,
    exposure: impl Fn(&Item) -> Exposure,
) -> HostResult<Findings> {
    let (project, instance, node) = place.columns();
    let matched = sql(
        "SELECT json_extract(matched, '$[0]'), matched_at, is_current, uncovered FROM task_advisory_places
         WHERE project_id IS ?1 AND instance_id IS ?2 AND node_id IS ?3",
    )?
    .bind(project)
    .bind(instance)
    .bind(node)
    .select_one()
    .await
    .map_err(database_error)?;
    let Some(matched) = matched else {
        return Ok(Findings::none());
    };
    let of: Option<String> = matched.try_get(0).map_err(database_error)?;
    let is_current: bool = matched.try_get(2).map_err(database_error)?;
    let uncovered: String = matched.try_get(3).map_err(database_error)?;
    let uncovered: Vec<Option<i64>> = decode(&uncovered)?;
    let uncovered = uncovered.iter();
    let uncovered = uncovered.filter(|one| tool.is_none() || **one == tool);
    let uncovered = uncovered.count();
    let all = place::all(host).await?;
    let is_same = all
        .iter()
        .any(|(other, now)| other == place && Some(now) == of.as_ref());
    let rows = sql(
        "SELECT id, advisory_id, components, evidence, first_seen_at, last_seen_at, closed_at, closed_reason
         FROM task_advisory_findings f
         WHERE project_id IS ?1 AND instance_id IS ?2 AND node_id IS ?3
           AND (?4 IS NULL OR EXISTS (SELECT 1 FROM json_each(f.components) WHERE value ->> '$.tool_id' = ?4))",
    )?
    .bind(project)
    .bind(instance)
    .bind(node)
    .bind(tool)
    .select()
    .await
    .map_err(database_error)?;
    let mut found = rows
        .iter()
        .map(Stored::read)
        .collect::<HostResult<Vec<_>>>()?;
    let open = found
        .iter()
        .filter(|one| one.item.closed_at.is_none())
        .count();
    let closed = found.len() - open;
    describe(&mut found).await?;
    found.sort_by_key(|one| {
        let item = &one.item;
        let exploited = |one: &Published| one.record.known_exploited.is_some();
        let is_exploited = item.advisories.iter().any(exploited);
        let latest = item.closed_at.as_ref().unwrap_or(&item.first_seen_at);
        let latest = Reverse(latest.clone());
        (item.closed_at.is_some(), !is_exploited, latest, item.id)
    });
    found.truncate(LIMIT);
    history(&mut found).await?;
    let items = found.into_iter().map(|one| {
        let is_open = one.item.closed_at.is_none();
        Item {
            exposure: is_open.then(|| exposure(&one.item)),
            ..one.item
        }
    });
    Ok(Findings {
        // Of a Tool that nothing can be compared with, that there is no finding says nothing.
        state: if tool.is_some() && uncovered > 0 {
            if open == 0 {
                State::Unknown
            } else {
                State::Stale
            }
        } else if is_same && is_current && standing == Standing::Confirmed {
            State::Current
        } else {
            State::Stale
        },
        matched_at: matched.try_get(1).map_err(database_error)?,
        open,
        closed,
        uncovered: Some(uncovered),
        items: items.collect(),
    })
}

/// Adds what is published of each of them: every record of its advisory for its packages, also one that was withdrawn or no longer
/// names the version.
async fn describe(found: &mut [Stored]) -> HostResult<()> {
    let advisories = encode(
        &found
            .iter()
            .map(|one| one.advisory)
            .collect::<BTreeSet<_>>(),
    )?;
    let rows = sql(
        "SELECT advisory_id, record, package, facts FROM task_advisory_records
         WHERE advisory_id IN (SELECT value FROM json_each(?1)) ORDER BY record, package",
    )?
    .bind(&advisories)
    .select()
    .await
    .map_err(database_error)?;
    let mut facts: BTreeMap<i64, Vec<(String, String, Record)>> = BTreeMap::new();
    for row in rows {
        let text = |column: usize| row.try_get::<String>(column).map_err(database_error);
        let of = row.try_get(0).map_err(database_error)?;
        let record = (text(1)?, text(2)?, decode(&text(3)?)?);
        facts.entry(of).or_default().push(record);
    }
    let rows = sql("SELECT advisory_id, name FROM task_advisory_names
         WHERE advisory_id IN (SELECT value FROM json_each(?1))")?
    .bind(&advisories)
    .select()
    .await
    .map_err(database_error)?;
    let mut names: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
    for row in rows {
        let of = row.try_get(0).map_err(database_error)?;
        let name = row.try_get(1).map_err(database_error)?;
        names.entry(of).or_default().insert(name);
    }
    for one in found {
        one.item.ids = names.get(&one.advisory).cloned().unwrap_or_default();
        let packages = one.packages();
        let records = facts.get(&one.advisory).into_iter().flatten();
        let records = records.filter(|(_, package, _)| packages.contains(package));
        let records = records.cloned().map(|(id, package, record)| Published {
            id,
            package,
            record,
        });
        one.item.advisories = records.collect();
        let severities = one.item.advisories.iter();
        let severities = severities.filter(|record| one.is_affected_by(&record.id));
        let severities = severities.filter_map(|one| one.record.severity.as_ref());
        one.item.severity = severities.min_by_key(|one| one.basis).cloned();
    }
    Ok(())
}

/// Adds what changed of each of them, and of what its records say of its packages since it was first seen.
async fn history(found: &mut [Stored]) -> HostResult<()> {
    let advisories = encode(
        &found
            .iter()
            .map(|one| one.advisory)
            .collect::<BTreeSet<_>>(),
    )?;
    let rows = sql(
        "SELECT advisory_id, finding_id, record, package, at, kind, before, after FROM task_advisory_changes
         WHERE advisory_id IN (SELECT value FROM json_each(?1)) ORDER BY id DESC",
    )?
    .bind(advisories)
    .select()
    .await
    .map_err(database_error)?;
    for row in rows {
        let option = |column| {
            row.try_get::<Option<String>>(column)
                .map_err(database_error)
        };
        let advisory: i64 = row.try_get(0).map_err(database_error)?;
        let finding: Option<i64> = row.try_get(1).map_err(database_error)?;
        let record = option(2)?.zip(option(3)?);
        let at: String = row.try_get(4).map_err(database_error)?;
        let value = |text: Option<String>| text.as_deref().map(decode::<Value>).transpose();
        let change = json!({
            "at": at, "kind": option(5)?,
            "advisory_id": record.as_ref().map(|(id, _)| id),
            "package": record.as_ref().map(|(_, package)| package),
            "before": value(option(6)?)?, "after": value(option(7)?)?,
        });
        for one in found.iter_mut().filter(|one| one.advisory == advisory) {
            let is_of = match (finding, &record) {
                (Some(finding), _) => finding == one.item.id,
                (None, Some((_, package))) => {
                    at >= one.item.first_seen_at && one.packages().contains(package)
                }
                (None, None) => at >= one.item.first_seen_at,
            };
            if is_of && one.item.changes.len() < CHANGES {
                one.item.changes.push(change.clone());
            }
        }
    }
    Ok(())
}
