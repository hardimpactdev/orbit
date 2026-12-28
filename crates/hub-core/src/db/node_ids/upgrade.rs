//! `2026_12_28_990000_node_ids`: gives every node an identity and moves every reference to it, and the way back for a
//! release that does not stay (`hub_release::candidate`).
//!
//! A reference moves only when it can mean one node. A name names a node of today when a node has it and the reference was
//! made since that node came: an older one belongs to an earlier node of the same name. A record that can change its node
//! may be older than the node it names now, so other evidence of the assignment counts for it too ([`Moved`]). An
//! idempotency scope or a hold's consumer names a node when its address and creation time are both that node's. What still
//! decides something (a placement, a reservation, an open Operation) and names no such node fails the whole migration,
//! which leaves the database as it was. What only records the past keeps the name it has, which no identity equals.

use laravel::db::{AssertSqlSafe, Row, Transaction};
use serde_json::Value;

use super::{TARGETS, targets};
use crate::db::{Result, hub_rename, replicas};
use crate::node_id::NodeId;

/// The migration's name in `migrations`.
pub const MIGRATION: &str = "2026_12_28_990000_node_ids";

/// A column without a foreign key that names a node. `r` is its table in both expressions.
struct Reference {
    table: &'static str,
    column: &'static str,
    /// Whether the row still decides something, so that its node must be known.
    live: &'static str,
    /// The earliest time the reference can be from. One to a node older than that is that node's.
    since: Option<&'static str>,
    moved: Option<Moved>,
}

/// How to tell the node of a reference that its record may have got after it was made.
struct Moved {
    /// The Instance of the row, where it runs: its key leads to a node of today. `r` is the row.
    instance: &'static str,
    /// The latest time the reference can be from. One to a node younger than that is an earlier node's; for one in
    /// between, today's node must be the only one that ever had the name.
    until: Option<&'static str>,
}

impl Reference {
    const fn moved(mut self, instance: &'static str, until: Option<&'static str>) -> Self {
        self.moved = Some(Moved { instance, until });
        self
    }
}

const fn reference(
    table: &'static str,
    column: &'static str,
    live: &'static str,
    since: Option<&'static str>,
) -> Reference {
    Reference {
        table,
        column,
        live,
        since,
        moved: None,
    }
}

const ALWAYS: &str = "1";
const MADE: Option<&str> = Some("r.created_at");
const OPEN: &str = "r.status IN ('queued', 'running') AND r.node <> '*'";
const NOT_CLEANED: &str = "r.phase <> 'cleaned'";
/// The task of row `r`, while it has not ended.
const TASK_OPEN: &str = "EXISTS (SELECT 1 FROM tasks t WHERE t.id = r.task_id
    AND t.status NOT IN ('completed', 'failed', 'cancelled'))";
const TASK_MADE: Option<&str> = Some("(SELECT t.created_at FROM tasks t WHERE t.id = r.task_id)");

/// Every column without a foreign key that names a node, other than the activity log, which keeps the names it recorded.
const REFERENCES: [Reference; 22] = [
    reference("operations", "node", OPEN, MADE),
    reference("vpn", "hub_node", ALWAYS, None),
    // An answer can also be for a VPN peer, which is no node yet.
    reference(
        "private_dns_records",
        "requester",
        "r.requester <> '' AND NOT EXISTS (SELECT 1 FROM vpn_peers p WHERE p.name = r.requester)",
        None,
    ),
    // A transfer moves it with its Instance.
    reference("conn_environments", "node", ALWAYS, MADE)
        .moved("n.id = r.instance_id", Some("r.updated_at")),
    reference("conn_port_reservations", "node", ALWAYS, MADE),
    // A reservation counts only while its Operation runs.
    reference(
        "capacity_reservations",
        "node",
        "EXISTS (SELECT 1 FROM operations o WHERE o.id = r.operation_id AND o.status IN ('queued', 'running'))",
        MADE,
    ),
    reference("instance_replicas", "source", ALWAYS, None),
    reference(
        "github_oauth_states",
        "caller_node",
        "julianday(r.expires_at) > julianday('now')",
        None,
    ),
    reference("ci_scaleset_proofs", "node", NOT_CLEANED, MADE),
    reference("ci_scaleset_macos_sets", "node", NOT_CLEANED, MADE),
    reference("ci_scaleset_macos_assignments", "node", NOT_CLEANED, MADE),
    reference("metrics_stack", "node", ALWAYS, None),
    reference("analytics_stack", "node", ALWAYS, None),
    // A node the stack left keeps its secrets for the volumes it still has.
    reference(
        "analytics_runtime",
        "node",
        "r.node IN (SELECT s.node FROM analytics_stack s)",
        None,
    ),
    reference("task_project_runners", "node", ALWAYS, None),
    reference(
        "tasks",
        "runner_node",
        "r.status NOT IN ('completed', 'failed', 'cancelled')",
        MADE,
    )
    .moved(
        "n.id = (SELECT b.instance_id FROM task_instances b WHERE b.task_id = r.id)",
        Some("r.updated_at"),
    ),
    reference(
        "task_instances",
        "host",
        "r.slot_taken_at IS NOT NULL OR r.instance_id IS NOT NULL",
        Some(
            "COALESCE(r.slot_taken_at, (SELECT t.created_at FROM tasks t WHERE t.id = r.task_id))",
        ),
    )
    .moved("n.id = r.instance_id", None),
    // A retry is recorded before it is due.
    reference("task_retries", "node", TASK_OPEN, TASK_MADE).moved(
        "n.id = (SELECT b.instance_id FROM task_instances b WHERE b.task_id = r.task_id)",
        Some("r.next_at"),
    ),
    reference(
        "task_start_failovers",
        "node",
        TASK_OPEN,
        Some("r.failed_at"),
    ),
    // What a node told before. It counts only when the same node tells it again.
    reference("conn_observations_taken", "node", "0", Some("r.taken_at")),
    // Who sent a draft before. A sender that is gone sends none again.
    reference("task_submissions", "caller", "0", MADE),
    reference(
        "upcloud_changes",
        "node",
        "0",
        Some("datetime(r.recorded_at, 'unixepoch')"),
    ),
];

/// The tables whose `caller` is an idempotency scope ([`crate::access::Caller::idempotency_scope`]).
const SCOPES: [&str; 3] = [
    "operation_idempotency_keys",
    "cluster_idempotency_keys",
    "annotation_requests",
];

/// What an idempotency scope appends for an Instance ([`crate::access::instance_caller::InstanceCaller`]).
const INSTANCE: &str = " instance ";

/// The nodes while the references move: each identity with the name, address and creation time that named it.
const NODES: &str = "CREATE TEMP TABLE identities (
        id TEXT NOT NULL PRIMARY KEY,
        name TEXT NOT NULL,
        scope TEXT,
        created_at TEXT,
        -- Whether an earlier node had the name: it left Operations from before this one.
        reused INTEGER NOT NULL DEFAULT 0
    )";

/// What `nodes` has besides its columns. [`undo`] leaves these out.
const ADDED: [&str; 5] = [
    "CREATE UNIQUE INDEX nodes_name_folded ON nodes (lower(name))",
    "CREATE TRIGGER nodes_id_immutable BEFORE UPDATE OF id ON nodes
     BEGIN SELECT RAISE(ABORT, 'node.id_immutable'); END",
    "CREATE TABLE former_nodes (id TEXT NOT NULL PRIMARY KEY, name TEXT NOT NULL)",
    "CREATE TRIGGER nodes_delete_former AFTER DELETE ON nodes
     BEGIN INSERT INTO former_nodes (id, name) VALUES (OLD.id, OLD.name); END",
    "CREATE VIEW node_names (id, name) AS
     SELECT id, name FROM nodes UNION ALL SELECT id, name FROM former_nodes",
];

const FORMER_KEY: &str = "name TEXT PRIMARY KEY,";
const KEY: &str = "id TEXT NOT NULL PRIMARY KEY, name TEXT NOT NULL UNIQUE,";

/// Which way the references move.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    ToIds,
    ToNames,
}

impl Way {
    /// The column of `nodes` a reference holds before and after.
    fn columns(self) -> (&'static str, &'static str) {
        match self {
            Self::ToIds => ("name", "id"),
            Self::ToNames => ("id", "name"),
        }
    }

    /// `sql` of a table with its keys to `nodes` on the other column.
    fn table(self, table: &str, sql: &str) -> String {
        let (from, to) = self.columns();
        let sql = ["nodes (", "nodes("]
            .into_iter()
            .fold(sql.to_owned(), |sql, parent| {
                sql.replace(
                    &format!("REFERENCES {parent}{from})"),
                    &format!("REFERENCES {parent}{to})"),
                )
            });
        match (table, self) {
            ("nodes", Self::ToIds) => sql.replacen(FORMER_KEY, KEY, 1),
            ("nodes", Self::ToNames) => sql.replacen(KEY, FORMER_KEY, 1),
            _ => sql,
        }
    }

    /// `sql` of the trigger `name`, which compares the same column.
    fn trigger(self, name: &str, sql: &str) -> String {
        let (from, to) = self.columns();
        if name == "operations_insert_hub_rename" {
            match self {
                Self::ToIds => hub_rename::OPERATIONS_TRIGGER,
                Self::ToNames => hub_rename::FORMER_OPERATIONS_TRIGGER,
            }
            .to_owned()
        } else if name.starts_with("nodes_delete_") {
            sql.replace(&format!("OLD.{from}"), &format!("OLD.{to}"))
        } else {
            sql.to_owned()
        }
    }
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn refused(reference: impl std::fmt::Display, name: &str) -> laravel::Error {
    laravel::Error::msg(format!(
        "{reference} names node {name:?}, which is no single node of today; nothing was changed"
    ))
}

async fn run(tx: &mut Transaction<'_>, sql: impl Into<String>) -> Result<()> {
    tx.query(AssertSqlSafe(sql.into())).statement().await?;
    Ok(())
}

async fn rows(tx: &mut Transaction<'_>, sql: impl Into<String>) -> Result<Vec<Row>> {
    tx.query(AssertSqlSafe(sql.into())).select().await
}

async fn texts(tx: &mut Transaction<'_>, sql: impl Into<String>) -> Result<Vec<String>> {
    rows(tx, sql).await?.iter().map(|r| r.try_get(0)).collect()
}

/// Whether the database has `table`: an extension may have made none.
async fn has_table(tx: &mut Transaction<'_>, table: &str) -> Result<bool> {
    crate::db::hub_names::has_table(tx, table).await
}

/// The condition that identity `i` can be what a reference made at `since` names.
fn no_younger(since: Option<&str>) -> String {
    // A time that does not read tells nothing.
    since.map_or_else(String::new, |since| {
        format!(" AND COALESCE(julianday(i.created_at) <= julianday({since}), 1)")
    })
}

/// [`no_younger`] for `reference`, or what else shows that identity `i` is what it names.
fn names(reference: &Reference) -> String {
    let Reference {
        column,
        since: Some(since),
        moved: Some(Moved { instance, until }),
        ..
    } = reference
    else {
        return no_younger(reference.since);
    };
    let until = until.map_or_else(String::new, |until| {
        format!(" OR (julianday(i.created_at) <= julianday({until}) AND NOT i.reused)")
    });
    format!(
        " AND (COALESCE(julianday(i.created_at) <= julianday({since}), 1)
            OR EXISTS (SELECT 1 FROM instances n WHERE {instance} AND n.node = r.{column}){until})"
    )
}

/// The condition that `r` is not what an earlier node left under a name the Hub's own node took since
/// (`orbit-hub hub-rename`).
fn not_former(table: &str) -> &'static str {
    match table {
        "operations" => {
            " AND NOT EXISTS (SELECT 1 FROM hub_rename_history h WHERE h.source = 'operations' AND h.record = r.id)"
        }
        "upcloud_changes" => {
            " AND NOT EXISTS (SELECT 1 FROM hub_rename_history h WHERE h.source = 'upcloud_changes'
                AND h.record = CAST(r.id AS TEXT))"
        }
        _ => "",
    }
}

/// The migration.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> Result<()> {
    // What a start adds to the first schema comes after the migrations, so a database may not have all of it yet.
    crate::app::schema_migration::migrate(tx).await?;
    run(tx, NODES).await?;
    for row in rows(tx, "SELECT name, wireguard_ip, created_at FROM nodes").await? {
        let created: String = row.try_get(2)?;
        let scope = row
            .try_get::<Option<String>>(1)?
            .map(|address| format!("{address} {created}"));
        tx.query("INSERT INTO identities (id, name, scope, created_at) VALUES (?1, ?2, ?3, ?4)")
            .bind(NodeId::new().to_string())
            .bind(row.try_get::<String>(0)?)
            .bind(scope)
            .bind(created)
            .statement()
            .await?;
    }
    run(
        tx,
        "UPDATE identities SET reused = 1 WHERE EXISTS (SELECT 1 FROM operations o WHERE o.node = identities.name
             AND o.kind <> 'node.add' AND julianday(o.created_at) < julianday(identities.created_at))",
    )
    .await?;
    let mut references = Vec::new();
    for reference in &REFERENCES {
        if has_table(tx, reference.table).await? {
            references.push(reference);
        }
    }
    // Every check reads the names, before the first of them moves.
    for reference in &references {
        check(tx, reference).await?;
    }
    for reference in &references {
        let Reference { table, column, .. } = reference;
        let known = format!(
            "FROM identities i WHERE i.name = r.{column}{}{}",
            names(reference),
            not_former(table)
        );
        run(
            tx,
            format!(
                "UPDATE {table} AS r SET {column} = (SELECT i.id {known}) WHERE EXISTS (SELECT 1 {known})"
            ),
        )
        .await?;
    }
    for table in SCOPES {
        // The rest of a scope is empty or names the Instance the node spoke for.
        run(
            tx,
            format!(
                "UPDATE {table} AS r SET caller = i.id || substr(r.caller, length(i.scope) + 1) FROM identities i
                 WHERE r.caller = i.scope
                    OR (substr(r.caller, 1, length(i.scope) + {}) = i.scope || '{INSTANCE}'
                        AND substr(r.caller, length(i.scope) + {}) NOT GLOB '*[^0-9]*')",
                INSTANCE.len(),
                INSTANCE.len() + 1,
            ),
        )
        .await?;
    }
    move_inputs(tx, Way::ToIds).await?;
    move_replicas(tx, Way::ToIds).await?;
    rebuild(tx, Way::ToIds).await?;
    run(tx, "DROP TABLE identities").await
}

/// Refuses a live reference that names no node of today.
async fn check(tx: &mut Transaction<'_>, reference: &Reference) -> Result<()> {
    let Reference {
        table,
        column,
        live,
        ..
    } = reference;
    let unknown = texts(
        tx,
        format!(
            "SELECT r.{column} FROM {table} r WHERE r.{column} IS NOT NULL AND ({live})
               AND NOT EXISTS (SELECT 1 FROM identities i WHERE i.name = r.{column}{}) LIMIT 1",
            names(reference)
        ),
    )
    .await?;
    match unknown.first() {
        Some(name) => Err(refused(format_args!("{table}.{column}"), name)),
        None => Ok(()),
    }
}

/// The Operations whose input may name a node, in pages: some inputs are large.
fn inputs_after() -> String {
    let members: Vec<String> = TARGETS
        .iter()
        .chain(&["from", "source", "destination"])
        .map(|member| format!("json_type(params, '$.{member}') IS NOT NULL"))
        .collect();
    format!(
        "SELECT rowid, id, kind, params, status IN ('queued', 'running'), created_at FROM operations
         WHERE rowid > ?1 AND CASE WHEN json_valid(params) THEN {} ELSE 0 END ORDER BY rowid LIMIT 256",
        members.join(" OR ")
    )
}

/// The value the first column of `query` has for `value`, as `identities` knows it.
async fn look_up(
    tx: &mut Transaction<'_>,
    query: String,
    value: &str,
    since: &str,
) -> Result<Option<String>> {
    tx.query(AssertSqlSafe(query))
        .bind(value)
        .bind(since)
        .scalar::<String>()
        .await
}

/// Moves the nodes in Operation inputs, and who asked for a hold.
async fn move_inputs(tx: &mut Transaction<'_>, way: Way) -> Result<()> {
    let (from, to) = way.columns();
    // Everything the way back meets was written since, or moved by the way there.
    let (made, scope, id) = match way {
        Way::ToIds => (no_younger(Some("?2")), "scope", "id"),
        Way::ToNames => (String::new(), "id", "scope"),
    };
    let node =
        format!("SELECT i.{to} FROM identities i WHERE i.{from} = ?1 AND ?2 IS NOT NULL{made}");
    let identity =
        format!("SELECT i.{id} FROM identities i WHERE i.{scope} = ?1 AND ?2 IS NOT NULL");
    let page = inputs_after();
    let mut after = i64::MIN;
    loop {
        let rows = tx
            .query(AssertSqlSafe(page.clone()))
            .bind(after)
            .select()
            .await?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            after = row.try_get(0)?;
            let operation: String = row.try_get(1)?;
            let kind: String = row.try_get(2)?;
            let stored: String = row.try_get(3)?;
            let must = way == Way::ToIds && row.try_get::<bool>(4)?;
            let since: String = row.try_get(5)?;
            let mut input: Value = serde_json::from_str(&stored).map_err(|err| {
                laravel::Error::msg(format!("the input of Operation {operation}: {err}"))
            })?;
            let before = input.clone();
            for target in targets(&kind, &mut input) {
                match look_up(tx, node.clone(), target, &since).await? {
                    Some(found) => *target = found,
                    None if must => {
                        return Err(refused(format_args!("open Operation {operation}"), target));
                    }
                    None => {}
                }
            }
            if kind == crate::operations::conn::HOLD
                && let Some(Value::String(consumer)) = input.get_mut("consumer_identity")
            {
                match look_up(tx, identity.clone(), consumer, &since).await? {
                    Some(found) => *consumer = found,
                    None if must => {
                        return Err(laravel::Error::msg(format!(
                            "the consumer of open Operation {operation} is no single node of today; nothing was changed"
                        )));
                    }
                    None => {}
                }
                // Both members name the same node, or the hold is not this consumer's.
                if must && input["consumer_identity"] != input["consumer"] {
                    return Err(laravel::Error::msg(format!(
                        "the consumer of open Operation {operation} is no single node of today; nothing was changed"
                    )));
                }
            }
            if input != before {
                tx.query("UPDATE operations SET params = ?2 WHERE rowid = ?1")
                    .bind(after)
                    .bind(input.to_string())
                    .statement()
                    .await?;
            }
        }
    }
}

/// Moves the source and destination in what replication made and has yet to remove, and in the key of a stage. A plan is
/// as old as the Operation that is its generation. One that names no node of today keeps the name: what an earlier node
/// has can no longer be removed there, and no other node is asked to.
async fn move_replicas(tx: &mut Transaction<'_>, way: Way) -> Result<()> {
    let (from, to) = way.columns();
    let made = match way {
        Way::ToIds => no_younger(Some(
            "(SELECT o.created_at FROM operations o WHERE o.id = ?2)",
        )),
        Way::ToNames => String::new(),
    };
    let node =
        format!("SELECT i.{to} FROM identities i WHERE i.{from} = ?1 AND ?2 IS NOT NULL{made}");
    let mut moved = Vec::new();
    for row in rows(
        tx,
        "SELECT rowid, generation, staging, plan FROM instance_replica_resources ORDER BY rowid",
    )
    .await?
    {
        let (key, staging, plan): (String, bool, String) =
            (row.try_get(1)?, row.try_get(2)?, row.try_get(3)?);
        let resource = replicas::Recorded::read(&key, staging, &plan)?;
        let mut plan = resource.plan.clone();
        let generation = plan.generation.to_string();
        let mut gone = false;
        for end in [&mut plan.source, &mut plan.destination] {
            gone |= tx
                .query(AssertSqlSafe(format!(
                    "SELECT NOT EXISTS (SELECT 1 FROM identities WHERE {from} = ?1 AND created_at IS NOT NULL)"
                )))
                .bind(&*end)
                .scalar::<bool>()
                .await?
                .unwrap_or(true);
            if let Some(found) = look_up(tx, node.clone(), end, &generation).await? {
                *end = found;
            }
        }
        if plan != resource.plan {
            moved.push((gone, row.try_get::<i64>(0)?, resource.with(&plan)?));
        }
    }
    // Two nodes can have had one name, and so one key for a stage. The one that is gone keeps its identity then, which the
    // release before reads as a node it never meets.
    moved.sort_by_key(|(gone, rowid, _)| (*gone, *rowid));
    for (_, rowid, (key, plan)) in moved {
        tx.query("UPDATE OR IGNORE instance_replica_resources SET generation = ?2, plan = ?3 WHERE rowid = ?1")
            .bind(rowid)
            .bind(key)
            .bind(plan)
            .statement()
            .await?;
    }
    Ok(())
}

/// Each foreign key that leads to `nodes`, also through another table's key, as its table and column.
const KEYS: &str = "WITH RECURSIVE
        keys (tbl, col, parent, target) AS (
            SELECT m.name, p.\"from\", p.\"table\", p.\"to\"
            FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) p WHERE m.type = 'table'),
        leading (tbl, col) AS (
            VALUES ('nodes', '{from}')
            UNION
            SELECT keys.tbl, keys.col FROM keys JOIN leading ON keys.parent = leading.tbl AND keys.target = leading.col)
    SELECT DISTINCT tbl, col FROM leading WHERE tbl <> 'nodes' ORDER BY tbl, col";

/// Makes `nodes` and every table with a key to it again, with the key on the other column. The caller's transaction runs
/// with the foreign keys off and checks them all before it commits.
async fn rebuild(tx: &mut Transaction<'_>, way: Way) -> Result<()> {
    let (from, to) = way.columns();
    let keys = rows(tx, KEYS.replace("{from}", from)).await?;
    let mut tables: Vec<(String, Vec<String>)> = vec![("nodes".to_owned(), Vec::new())];
    for key in &keys {
        let (table, column): (String, String) = (key.try_get(0)?, key.try_get(1)?);
        match tables.last_mut() {
            Some((last, columns)) if *last == table => columns.push(column),
            _ => tables.push((table, vec![column])),
        }
    }
    // A rename reads every view and trigger, so none may name a table that is gone at that moment.
    let mut objects = Vec::new();
    for object in rows(
        tx,
        "SELECT type, name, tbl_name, sql FROM sqlite_schema
         WHERE type IN ('index', 'view', 'trigger') AND sql IS NOT NULL
         ORDER BY CASE type WHEN 'index' THEN 1 WHEN 'view' THEN 2 ELSE 3 END, rowid",
    )
    .await?
    {
        let kind: String = object.try_get(0)?;
        let name: String = object.try_get(1)?;
        let table: String = object.try_get(2)?;
        let sql: String = object.try_get(3)?;
        if kind != "index" {
            run(tx, format!("DROP {kind} {}", quoted(&name))).await?;
        }
        if kind == "index" && !tables.iter().any(|(rebuilt, _)| *rebuilt == table)
            || way == Way::ToNames && ADDED.contains(&sql.as_str())
        {
            continue;
        }
        objects.push(match kind.as_str() {
            "trigger" => way.trigger(&name, &sql),
            _ => sql,
        });
    }
    for (table, columns) in &tables {
        remake(tx, way, table, columns).await?;
    }
    for sql in objects {
        run(tx, sql).await?;
    }
    match way {
        Way::ToIds => {
            for sql in ADDED {
                run(tx, sql).await?;
            }
            // Records of two nodes with one name can be told apart now.
            run(tx, "DROP TABLE hub_rename_history").await?;
        }
        Way::ToNames => {
            for sql in ["DROP TABLE former_nodes", hub_rename::HISTORY] {
                run(tx, sql).await?;
            }
        }
    }
    // The keys were found by what they reference, not by how a table spells it.
    if let Some(key) = rows(tx, KEYS.replace("{from}", from)).await?.first() {
        return Err(laravel::Error::msg(format!(
            "{}.{} still references nodes.{from}, not nodes.{to}",
            key.try_get::<String>(0)?,
            key.try_get::<String>(1)?
        )));
    }
    Ok(())
}

/// Makes `table` again with its `columns`, which reference `nodes`, on the other key, and every row in its place.
async fn remake(tx: &mut Transaction<'_>, way: Way, table: &str, columns: &[String]) -> Result<()> {
    let (from, to) = way.columns();
    let name = quoted(table);
    let made = quoted(&format!("{table}_identities"));
    let definition: String = tx
        .query("SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1")
        .bind(table)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg(format!("the table {table} has no definition")))?;
    let body = definition
        .find('(')
        .map(|at| &definition[at..])
        .ok_or_else(|| laravel::Error::msg(format!("the table {table} has no columns")))?;
    let mut into = Vec::new();
    let mut values = Vec::new();
    for row in tx
        .query("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .bind(table)
        .select()
        .await?
    {
        let column: String = row.try_get(0)?;
        let quoted = quoted(&column);
        if columns.contains(&column) {
            // A key always led to a node. One that does not becomes no identity, which the check of the keys refuses.
            values.push(format!(
                "CASE WHEN r.{quoted} IS NULL THEN NULL
                 ELSE COALESCE((SELECT i.{to} FROM identities i WHERE i.{from} = r.{quoted}), r.{quoted}) END"
            ));
        } else if table == "nodes" && column == "id" {
            continue;
        } else {
            values.push(format!("r.{quoted}"));
        }
        into.push(quoted);
    }
    if table == "nodes" && way == Way::ToIds {
        into.push("id".to_owned());
        values.push("(SELECT i.id FROM identities i WHERE i.name = r.name)".to_owned());
    }
    // A dropped table forgets the IDs it gave out, and none may be given twice.
    let sequence = match has_table(tx, "sqlite_sequence").await? {
        true => {
            tx.query("SELECT seq FROM sqlite_sequence WHERE name = ?1")
                .bind(table)
                .scalar::<i64>()
                .await?
        }
        false => None,
    };
    run(
        tx,
        format!("CREATE TABLE {made} {}", way.table(table, body)),
    )
    .await?;
    run(
        tx,
        format!(
            "INSERT INTO {made} ({}) SELECT {} FROM {name} r ORDER BY r.rowid",
            into.join(", "),
            values.join(", ")
        ),
    )
    .await?;
    run(tx, format!("DROP TABLE {name}")).await?;
    run(tx, format!("ALTER TABLE {made} RENAME TO {name}")).await?;
    if let Some(sequence) = sequence {
        for sql in [
            "DELETE FROM sqlite_sequence WHERE name = ?1 AND ?2 IS NOT NULL",
            "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
        ] {
            tx.query(sql).bind(table).bind(sequence).statement().await?;
        }
    }
    Ok(())
}

/// Puts back what the release before the migration reads, with every row, also those written since. Runs with the foreign
/// keys off, like the migration.
pub async fn undo(tx: &mut Transaction<'_>) -> Result<()> {
    run(tx, NODES).await?;
    run(
        tx,
        "INSERT INTO identities (id, name, scope, created_at)
         SELECT n.id, n.name, m.wireguard_ip || ' ' || m.created_at, m.created_at
         FROM node_names n LEFT JOIN nodes m ON m.id = n.id",
    )
    .await?;
    for Reference { table, column, .. } in &REFERENCES {
        if has_table(tx, table).await? {
            run(
                tx,
                format!(
                    "UPDATE {table} AS r SET {column} = i.name FROM identities i WHERE i.id = r.{column}"
                ),
            )
            .await?;
        }
    }
    for table in SCOPES {
        run(
            tx,
            format!(
                "UPDATE {table} AS r SET caller = i.scope || substr(r.caller, length(i.id) + 1) FROM identities i
                 WHERE i.id = substr(r.caller, 1, length(i.id)) AND i.scope IS NOT NULL"
            ),
        )
        .await?;
    }
    move_inputs(tx, Way::ToNames).await?;
    move_replicas(tx, Way::ToNames).await?;
    rebuild(tx, Way::ToNames).await?;
    run(tx, "DROP TABLE identities").await
}
