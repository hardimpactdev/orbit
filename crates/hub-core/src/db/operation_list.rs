//! The list of Operations: which ones match, in which order, and how many there are.
//!
//! A page first finds the rows that it has and then reads them. Each order has an index that leads to the first of them, so a page
//! costs the same on a long history. A filter that few Operations match can make the search read on. It then reads an index that
//! holds all it asks for (`operations_duration`), or the few of a target or an error code.

use std::ops::Range;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_extension::insights::FinishedPlace;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Result, Status, json_list, opt_time, sql, time, ts};

/// The kinds of records that a filter by target may name.
pub const TARGET_KINDS: &[&str] = &[
    "node",
    "instance",
    "process",
    "route",
    "project",
    "task",
    "cluster",
    "operation",
    "database_connection",
    "database_server",
    "websocket_app",
    "schedule",
    "tool",
    "firewall_rule",
];

/// How many matches [`total`] counts.
pub const MOST_COUNTED: usize = 1000;

/// What an Operation is about.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Target {
    /// One of [`TARGET_KINDS`].
    #[serde(rename = "type")]
    pub kind: String,
    /// The ID that the record's own read takes. A node has the one it keeps under any name, and several nodes have `*`.
    pub id: Value,
    /// What it is called now. None when it is gone or has no name here. A task is named by its extension, for those who may
    /// read it ([`crate::extensions::task_targets`]).
    pub name: Option<String>,
    /// The title of a task that has a name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One row of the Operation list: the record without its input and result, which can be large (a `database.read`
/// result, a converge log) and hold secrets. [`super::get_operation`] reads the whole record.
#[derive(Debug, Clone, Serialize)]
pub struct OperationSummary {
    pub id: Uuid,
    pub node: String,
    pub kind: String,
    pub status: Status,
    pub target: Target,
    /// The phase that runs, or else the last one that did.
    pub step: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// A row with what orders it.
#[derive(Debug)]
pub struct Listed {
    pub operation: OperationSummary,
    pub rowid: i64,
    /// As stored: it sorts as text.
    finished_at: Option<String>,
    duration_ms: Option<i64>,
    end_recorded: Option<i64>,
}

/// What the record of a target is called, by its ID. One that was made after the Operation ended is another that got its number.
macro_rules! called {
    ($name:literal, $table:literal, $id:literal) => {
        concat!(
            "(SELECT ",
            $name,
            " FROM ",
            $table,
            " t WHERE t.",
            $id,
            " = target_id AND t.created_at <= COALESCE(operations.finished_at, '9'))"
        )
    };
}

/// The columns that [`listed`] reads.
const COLUMNS: &str = concat!(
    "rowid, finished_at, duration_ms, id, COALESCE((SELECT name FROM node_names n WHERE n.id = operations.node), node),
     kind, status, target_type, target_id,
     CASE target_type WHEN 'node' THEN (SELECT name FROM nodes t WHERE t.id = target_id) WHEN 'instance' THEN ",
    called!("name", "instances", "id"),
    " WHEN 'process' THEN ",
    called!("name", "processes", "id"),
    " WHEN 'route' THEN ",
    called!("domain", "routes", "id"),
    " WHEN 'project' THEN ",
    called!("name", "projects", "id"),
    " WHEN 'cluster' THEN ",
    called!("name", "clusters", "id"),
    " WHEN 'schedule' THEN ",
    called!("name", "schedules", "id"),
    " WHEN 'tool' THEN ",
    called!("package", "tools", "id"),
    " WHEN 'firewall_rule' THEN ",
    called!("label", "firewall_rules", "id"),
    " WHEN 'database_server' THEN ",
    called!("slug", "database_servers", "slug"),
    " WHEN 'database_connection' THEN ",
    called!("slug", "database_connections", "slug"),
    " WHEN 'websocket_app' THEN ",
    called!("name", "websocket_apps", "name"),
    " END,
     (SELECT phase FROM operation_progress p WHERE p.operation_id = operations.id
      ORDER BY p.state = 'running' DESC, p.updated_at DESC, p.position DESC LIMIT 1),
     error, error_code, created_at, finished_at, end_recorded"
);

/// Which Operations are listed. Every given filter must hold.
#[derive(Debug, Default)]
pub struct Filter<'a> {
    /// What their `node` may hold ([`nodes`]). `None` is anything.
    pub nodes: Option<Vec<String>>,
    pub kind: Option<&'a str>,
    pub status: Option<Status>,
    /// The type and ID of what they are about.
    pub target: Option<(&'a str, &'a str)>,
    pub error_code: Option<&'a str>,
    /// When they finished.
    pub window: Option<Range<DateTime<Utc>>>,
}

/// The order of the list, and the place in it after which a page begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    /// The newest first, from before this rowid.
    Newest(Option<i64>),
    /// The last one to finish first, and by ID when several finished at once. For a [`Filter::window`].
    Finished(Option<FinishedPlace>),
    /// The longest first, and by ID when several took equally long. Before them comes what had no recorded end when the first page
    /// was read, the newest first, so that one which ends while somebody reads on stays where it was. `last_end` is the last one
    /// that was recorded then, if there was any: the time that an end gives is from before it is recorded.
    Longest {
        last_end: Option<RecordedEnd>,
        after: Option<LongestPlace>,
    },
}

/// An Operation, and the place of its end in the order in which the ends on all nodes were recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEnd {
    id: String,
    /// It tells how many ended on other nodes, so it stays here: a cursor names the Operation.
    place: i64,
}

/// A place in [`Order::Longest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LongestPlace {
    Open { rowid: i64 },
    Ended { duration_ms: i64, id: String },
}

impl Order {
    /// The start of [`Order::Longest`] for the Operations on `nodes`.
    pub async fn longest(nodes: Option<&[String]>) -> Result<Self> {
        let last = match nodes {
            None => sql("SELECT id, end_recorded FROM operations INDEXED BY operations_end_recorded WHERE end_recorded =
                     (SELECT MAX(end_recorded) FROM operations INDEXED BY operations_end_recorded)")?,
            Some(nodes) => sql("SELECT id, end_recorded FROM operations INDEXED BY operations_end_recorded WHERE end_recorded =
                     (SELECT MAX((SELECT MAX(end_recorded) FROM operations INDEXED BY operations_node_end_recorded
                         WHERE node = n.value)) FROM json_each(?1) n)")?
                .bind(json_list(nodes)?),
        };
        let last_end = last.select().await?.first().map(recorded_end).transpose()?;
        Ok(Self::Longest {
            last_end,
            after: None,
        })
    }

    /// What a cursor holds to go on after `row`. It names the row: the rowid would tell how many others there are.
    pub fn position(&self, row: &Listed) -> String {
        match self {
            Self::Newest(_) => row.operation.id.to_string(),
            Self::Finished(_) => row.finished_place().position(),
            Self::Longest { last_end, .. } => {
                let (last, place) = last_end
                    .as_ref()
                    .map_or(("", 0), |end| (&end.id, end.place));
                match row.duration_ms {
                    Some(ms) if row.end_recorded.is_none_or(|end| end <= place) => {
                        format!("longest|{last}|{ms}|{}", row.operation.id)
                    }
                    _ => format!("longest|{last}|{}", row.operation.id),
                }
            }
        }
    }

    /// [`Order::Newest`] after the `position` of a cursor, if that is an Operation on `nodes`.
    pub async fn newest_after(position: &str, nodes: Option<&[String]>) -> Result<Option<Self>> {
        let rowid = accepted(position, nodes).await?;
        Ok(rowid.map(|rowid| Self::Newest(Some(rowid))))
    }

    /// [`Order::Longest`] after the `position` of a cursor, if that is one of it and names Operations on `nodes`.
    pub async fn longest_after(position: &str, nodes: Option<&[String]>) -> Result<Option<Self>> {
        let held = position
            .strip_prefix("longest|")
            .and_then(|held| held.split_once('|'));
        let Some((last, place)) = held else {
            return Ok(None);
        };
        let last_end = if last.is_empty() {
            None
        } else {
            let end = ended(last, nodes).await?;
            if end.is_none() {
                return Ok(None);
            }
            end
        };
        let after = match place.split_once('|') {
            None => accepted(place, nodes)
                .await?
                .map(|rowid| LongestPlace::Open { rowid }),
            Some((ms, id)) => {
                ms.parse()
                    .ok()
                    .zip(id.parse::<Uuid>().ok())
                    .map(|(duration_ms, id)| LongestPlace::Ended {
                        duration_ms,
                        id: id.to_string(),
                    })
            }
        };
        Ok(after.map(|after| Self::Longest {
            last_end,
            after: Some(after),
        }))
    }
}

/// The rowid of Operation `id`, if it is on `nodes`.
async fn accepted(id: &str, nodes: Option<&[String]>) -> Result<Option<i64>> {
    sql("SELECT rowid FROM operations
         WHERE id = ?1 AND (?2 IS NULL OR node IN (SELECT value FROM json_each(?2)))")?
    .bind(id)
    .bind(nodes.map(json_list).transpose()?)
    .scalar::<i64>()
    .await
}

/// The recorded end of Operation `id`, if it has one and is on `nodes`.
async fn ended(id: &str, nodes: Option<&[String]>) -> Result<Option<RecordedEnd>> {
    let found = sql("SELECT id, end_recorded FROM operations
         WHERE id = ?1 AND end_recorded IS NOT NULL AND (?2 IS NULL OR node IN (SELECT value FROM json_each(?2)))")?
    .bind(id)
    .bind(nodes.map(json_list).transpose()?)
    .select()
    .await?;
    found.first().map(recorded_end).transpose()
}

fn recorded_end(row: &Row) -> Result<RecordedEnd> {
    Ok(RecordedEnd {
        id: row.try_get(0)?,
        place: row.try_get(1)?,
    })
}

impl Listed {
    /// Its place in [`Order::Finished`].
    pub(super) fn finished_place(&self) -> FinishedPlace {
        FinishedPlace {
            at: self.finished_at.clone().unwrap_or_default(),
            id: self.operation.id.to_string(),
        }
    }
}

enum Bound {
    Text(String),
    Number(i64),
}

/// A statement in the making: the values of its placeholders, and the conditions of its search.
#[derive(Default)]
struct Search {
    values: Vec<Bound>,
    conditions: Vec<String>,
}

impl Search {
    fn text(&mut self, value: impl Into<String>) -> String {
        self.values.push(Bound::Text(value.into()));
        format!("?{}", self.values.len())
    }

    fn number(&mut self, value: i64) -> String {
        self.values.push(Bound::Number(value));
        format!("?{}", self.values.len())
    }

    /// The conditions of `f`, without those on the node and, when `lane` says that the search is for each, on the status.
    fn matching(f: &Filter<'_>, lane: bool) -> Self {
        let mut all = Self::default();
        if let Some(kind) = f.kind {
            let kind = all.text(kind);
            all.conditions.push(format!("kind = {kind}"));
        }
        if let Some(status) = f.status.filter(|_| !lane) {
            let status = all.text(status.as_str());
            all.conditions.push(format!("status = {status}"));
        }
        if let Some((kind, id)) = f.target {
            let (kind, id) = (all.text(kind), all.text(id));
            all.conditions
                .push(format!("target_type = {kind} AND target_id = {id}"));
        }
        if let Some(code) = f.error_code {
            let code = all.text(code);
            all.conditions.push(format!("error_code = {code}"));
        }
        if let Some(window) = &f.window {
            let (from, before) = (all.text(ts(window.start)), all.text(ts(window.end)));
            all.conditions
                .push(format!("finished_at >= {from} AND finished_at < {before}"));
        }
        all
    }

    /// Only Operations on `nodes`. The plus keeps the planner from reading all of each node to sort them.
    fn on(&mut self, nodes: Option<&[String]>) -> Result<()> {
        if let Some(nodes) = nodes {
            let nodes = self.text(json_list(nodes)?);
            self.conditions
                .push(format!("+node IN (SELECT value FROM json_each({nodes}))"));
        }
        Ok(())
    }

    /// The rowids of those on `nodes` whose end was recorded after `place`. It goes to them on each node: the nodes may have had no
    /// end for long, and all that ended on others since is no part of the search.
    fn ended_after(&mut self, place: i64, nodes: Option<&[String]>) -> Result<String> {
        let place = self.number(place);
        let Some(nodes) = nodes else {
            return Ok(format!(
                "SELECT rowid FROM operations INDEXED BY operations_end_recorded WHERE end_recorded > {place}"
            ));
        };
        let nodes = self.text(json_list(nodes)?);
        Ok(format!(
            "SELECT l.rowid FROM json_each({nodes}) n CROSS JOIN operations l INDEXED BY operations_node_end_recorded
             WHERE l.node = n.value AND l.end_recorded > {place}"
        ))
    }

    fn conditions(&self) -> String {
        if self.conditions.is_empty() {
            "true".to_owned()
        } else {
            self.conditions.join(" AND ")
        }
    }

    /// The first `limit` rows by `order` that the search finds through `index`, in each of `lanes` if there are any.
    async fn rows(
        mut self,
        index: &str,
        lanes: &[String],
        order: &str,
        limit: usize,
    ) -> Result<Vec<Listed>> {
        let limit = self.number(i64::try_from(limit).unwrap_or(i64::MAX));
        let mut found = format!(
            "SELECT rowid FROM operations {index} WHERE {} ORDER BY {order} LIMIT {limit}",
            self.conditions()
        );
        if !lanes.is_empty() {
            let lanes = lanes.join(" CROSS JOIN ");
            found = format!(
                "SELECT o.rowid FROM {lanes} CROSS JOIN operations o ON o.rowid IN ({found})"
            );
        }
        let text = format!(
            "SELECT {COLUMNS} FROM operations WHERE rowid IN ({found}) ORDER BY {order} LIMIT {limit}"
        );
        self.select(text).await?.iter().map(listed).collect()
    }

    /// `text` holds fixed parts of this module and numbered placeholders only.
    async fn select(self, text: String) -> Result<Vec<Row>> {
        let mut query = laravel::db::default_connection()?.query(laravel::db::AssertSqlSafe(text));
        for value in self.values {
            query = match value {
                Bound::Text(text) => query.bind(text),
                Bound::Number(number) => query.bind(number),
            };
        }
        query.select().await
    }
}

/// The search for `f`, the index that leads to it, and the lanes it goes through: what few Operations have in common, or else
/// each status and time when `ended`, and each node. A page and its count take the same path.
fn path(f: &Filter<'_>, ended: bool) -> Result<(Search, &'static str, Vec<String>)> {
    let nodes = f.nodes.as_deref();
    let narrow = match (f.target, f.error_code) {
        (Some(_), _) => Some("INDEXED BY operations_target"),
        (None, Some(_)) => Some("INDEXED BY operations_error"),
        (None, None) => None,
    };
    let mut search = Search::matching(f, ended && narrow.is_none());
    if let Some(index) = narrow {
        search.on(nodes)?;
        return Ok((search, index, Vec::new()));
    }
    let mut lanes = Vec::new();
    if ended {
        let statuses = match f.status {
            Some(status) => vec![status.as_str()],
            None => [Status::Succeeded, Status::Failed, Status::Cancelled]
                .map(Status::as_str)
                .to_vec(),
        };
        let statuses = search.text(json_list(&statuses)?);
        search.conditions.push("status = s.value".to_owned());
        lanes.push(format!("json_each({statuses}) s"));
    }
    if let Some(nodes) = nodes {
        let nodes = search.text(json_list(nodes)?);
        search.conditions.push("node = n.value".to_owned());
        lanes.push(format!("json_each({nodes}) n"));
    }
    let index = match (ended, nodes) {
        (true, None) => "INDEXED BY operations_finished",
        (true, Some(_)) => "INDEXED BY operations_node_finished",
        (false, None) => "",
        (false, Some(_)) => "INDEXED BY operations_node_accepted",
    };
    Ok((search, index, lanes))
}

/// What `node` of the Operations that a caller finds may hold: those of the nodes it has `reached`, if it does not reach all, and
/// of the node called `name`, if one is asked for.
///
/// A name finds what the node that has it now did, and only that. When no node has it, it finds what the ones that are gone did
/// under it.
pub async fn nodes(reached: Option<&[Uuid]>, name: Option<&str>) -> Result<Option<Vec<String>>> {
    let reached: Option<Vec<String>> = reached.map(|all| all.iter().map(Uuid::to_string).collect());
    let Some(name) = name else {
        return Ok(reached);
    };
    let named = sql(
        "SELECT id FROM nodes WHERE name = ?1
         UNION ALL SELECT id FROM former_nodes WHERE name = ?1 AND NOT EXISTS (SELECT 1 FROM nodes WHERE name = ?1)
         UNION ALL SELECT ?1 WHERE NOT EXISTS (SELECT 1 FROM nodes WHERE name = ?1)",
    )?
    .bind(name)
    .select()
    .await?;
    let mut named: Vec<String> = named
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_>>()?;
    if let Some(reached) = reached {
        named.retain(|node| reached.contains(node));
    }
    Ok(Some(named))
}

/// The Operations of `f` in `order`, at most `limit`.
pub async fn list(f: &Filter<'_>, order: &Order, limit: usize) -> Result<Vec<Listed>> {
    const ENDED: &str = "finished_at DESC, id DESC";
    const LONGEST: &str = "duration_ms DESC, id DESC";
    const NEWEST: &str = "rowid DESC";
    let nodes = f.nodes.as_deref();
    match order {
        Order::Newest(before) => {
            let (mut search, index, lanes) = path(f, false)?;
            if let Some(before) = before {
                let before = search.number(*before);
                search.conditions.push(format!("rowid < {before}"));
            }
            search.rows(index, &lanes, NEWEST, limit).await
        }
        Order::Finished(after) => {
            let (mut search, index, lanes) = path(f, true)?;
            if let Some(after) = after {
                let (at, id) = (search.text(&after.at), search.text(&after.id));
                search.conditions.push(format!(
                    "finished_at <= {at} AND (finished_at < {at} OR id < {id})"
                ));
            }
            search.rows(index, &lanes, ENDED, limit).await
        }
        Order::Longest { last_end, after } => {
            let last_end = last_end.as_ref().map_or(0, |end| end.place);
            let mut rows = Vec::new();
            if !matches!(after, Some(LongestPlace::Ended { .. })) {
                let mut open = Search::matching(f, false);
                open.on(nodes)?;
                let later = open.ended_after(last_end, nodes)?;
                open.conditions.push(format!(
                    "rowid IN (SELECT rowid FROM operations INDEXED BY operations_duration WHERE duration_ms IS NULL
                     UNION ALL {later})"
                ));
                if let Some(LongestPlace::Open { rowid }) = after {
                    let rowid = open.number(*rowid);
                    open.conditions.push(format!("rowid < {rowid}"));
                }
                rows = open.rows("", &[], NEWEST, limit).await?;
            }
            if rows.len() < limit {
                let mut ended = Search::matching(f, false);
                ended.on(nodes)?;
                let later = ended.ended_after(last_end, nodes)?;
                ended.conditions.push(format!(
                    "duration_ms IS NOT NULL AND rowid NOT IN ({later})"
                ));
                if let Some(LongestPlace::Ended { duration_ms, id }) = after {
                    let (ms, id) = (ended.number(*duration_ms), ended.text(id));
                    ended.conditions.push(format!(
                        "duration_ms <= {ms} AND (duration_ms < {ms} OR id < {id})"
                    ));
                }
                let index = "INDEXED BY operations_duration";
                let left = limit - rows.len();
                rows.extend(ended.rows(index, &[], LONGEST, left).await?);
            }
            Ok(rows)
        }
    }
}

/// The ID of the task that Operation `id` is about, if it is about one.
pub async fn task(id: Uuid) -> Result<Option<i64>> {
    sql("SELECT CAST(target_id AS INTEGER) FROM operations WHERE id = ?1 AND target_type = 'task'")?
        .bind(id.to_string())
        .scalar::<i64>()
        .await
}

/// How many Operations match `f`, up to [`MOST_COUNTED`], and whether there are more.
pub async fn total(f: &Filter<'_>) -> Result<(usize, bool)> {
    let (mut search, mut index, mut lanes) = path(f, f.window.is_some() || f.status.is_some())?;
    if index.is_empty() {
        index = "INDEXED BY operations_duration";
    }
    lanes.push(format!("operations {index}"));
    let limit = search.number(MOST_COUNTED as i64 + 1);
    let text = format!(
        "SELECT COUNT(*) FROM (SELECT 1 FROM {} WHERE {} LIMIT {limit})",
        lanes.join(" CROSS JOIN "),
        search.conditions()
    );
    let rows = search.select(text).await?;
    let counted: i64 = rows.first().map_or(Ok(0), |row| row.try_get(0))?;
    let counted = usize::try_from(counted).unwrap_or(0);
    Ok((counted.min(MOST_COUNTED), counted > MOST_COUNTED))
}

fn listed(r: &Row) -> Result<Listed> {
    let id: String = r.try_get(3)?;
    let (kind, target): (String, String) = (r.try_get(7)?, r.try_get(8)?);
    let number = match kind.as_str() {
        "node" | "schedule" | "database_server" | "database_connection" | "websocket_app" => None,
        _ => target.parse::<i64>().ok(),
    };
    Ok(Listed {
        rowid: r.try_get(0)?,
        finished_at: r.try_get(1)?,
        duration_ms: r.try_get(2)?,
        end_recorded: r.try_get(15)?,
        operation: OperationSummary {
            id: id.parse().unwrap_or_default(),
            node: r.try_get(4)?,
            kind: r.try_get(5)?,
            status: Status::parse(&r.try_get::<String>(6)?).unwrap_or(Status::Failed),
            target: Target {
                kind,
                id: number.map_or_else(|| json!(target), |id| json!(id)),
                name: r.try_get(9)?,
                title: None,
            },
            step: r.try_get(10)?,
            error: r.try_get(11)?,
            error_code: r.try_get(12)?,
            created_at: time(r, 13)?,
            finished_at: opt_time(r, 14)?,
        },
    })
}
