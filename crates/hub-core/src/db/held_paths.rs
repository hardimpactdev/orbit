//! The paths that running Operations opened before they use them (`firewall_held_paths`), and what a change that failed may have
//! left in an Instance (`instance_unfinished_environments`): values in its `.env`, or another websocket listener on one side.
//!
//! A path ends with its Operation: in the transaction that ends it ([`end`]), or at the next start when that Operation ended
//! without this release ([`end_left`]). The one exception is the path of something unfinished, which the running app may use.
//! That of an environment stays until a later change writes or removes the same keys ([`settle`]). Those of a side whose listener
//! is unresolved ([`keep_listeners`]) stay until it is certain again (`db::websockets::bind`). Both go with the Instance.

use chrono::Utc;
use laravel::db::Row;
use orbit_proto::firewall::exposure::{Path, Protocol, Zone};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::websockets::Side;
use super::{Encrypted, Result, encrypt, sql, ts};
use crate::firewall::exposures::Opening;

/// One path that an Operation, or something unfinished, keeps open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub opening: Opening,
    pub operation: Uuid,
    /// The Instance whose unfinished environment, or unresolved listener, keeps it. None is a path that ends with `operation`.
    pub unfinished: Option<i64>,
    /// The side of that Instance whose listener is unresolved. None is the path of an environment, or of `operation` alone.
    pub side: Option<Side>,
}

/// The wire name of a zone, protocol or path.
fn name(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => Ok(name),
        _ => Err(laravel::Error::msg("a held path does not serialize")),
    }
}

fn named<T: DeserializeOwned>(row: &Row, column: usize) -> Result<T> {
    serde_json::from_value(Value::String(row.try_get(column)?))
        .map_err(|e| laravel::Error::msg(format!("a held path does not read: {e}")))
}

/// The opening in the first seven columns of `row`.
fn opening(row: &Row) -> Result<Opening> {
    Ok(Opening {
        node: row.try_get(0)?,
        consumer: row.try_get(1)?,
        service: row.try_get(2)?,
        zone: named::<Zone>(row, 3)?,
        port: row.try_get(4)?,
        protocol: named::<Protocol>(row, 5)?,
        path: named::<Path>(row, 6)?,
        at: None,
    })
}

/// Every held path, in the order they were opened.
pub async fn list() -> Result<Vec<Held>> {
    sql(
        "SELECT n.name, c.name, p.service, p.zone, p.port, p.protocol, p.path, p.operation_id, u.instance_id, u.side
         FROM firewall_held_paths p JOIN nodes n ON n.id = p.node LEFT JOIN nodes c ON c.id = p.consumer_node
         LEFT JOIN instance_unfinished_environments u ON u.id = p.unfinished_id
         ORDER BY p.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(Held {
            opening: opening(r)?,
            operation: r
                .try_get::<String>(7)?
                .parse()
                .map_err(|_| laravel::Error::msg("a held path names no Operation"))?,
            unfinished: r.try_get(8)?,
            side: r
                .try_get::<Option<String>>(9)?
                .map(|side| Side::named(&side))
                .transpose()?,
        })
    })
    .collect()
}

/// Opens `openings` for `operation`. One it holds already stays as it is. What something unfinished keeps does not count: it can
/// end before the Operation does.
pub async fn hold(operation: Uuid, openings: &[Opening]) -> Result<()> {
    super::transaction(async |_| {
        for o in openings {
            open(operation, o, None).await?;
        }
        Ok(())
    })
    .await
}

/// Opens `o` for `operation`, or for what it leaves `unfinished`, unless that has it already.
async fn open(operation: Uuid, o: &Opening, unfinished: Option<i64>) -> Result<()> {
    // A consumer nobody has breaks the foreign key. NULL would let in everyone.
    sql(
        "INSERT INTO firewall_held_paths (operation_id, node, consumer_node, service, zone, port, protocol, path, unfinished_id)
         SELECT ?1, (SELECT id FROM nodes WHERE name = ?2), COALESCE((SELECT id FROM nodes WHERE name = ?3), ?3),
                ?4, ?5, ?6, ?7, ?8, ?9 WHERE NOT EXISTS (
             SELECT 1 FROM firewall_held_paths WHERE operation_id = ?1 AND unfinished_id IS ?9
             AND node = (SELECT id FROM nodes WHERE name = ?2)
             AND consumer_node IS (SELECT id FROM nodes WHERE name = ?3)
             AND service = ?4 AND zone = ?5 AND port = ?6 AND protocol = ?7 AND path = ?8)",
    )?
    .bind(operation.to_string())
    .bind(&o.node)
    .bind(&o.consumer)
    .bind(&o.service)
    .bind(name(&o.zone)?)
    .bind(o.port)
    .bind(name(&o.protocol)?)
    .bind(name(&o.path)?)
    .bind(unfinished)
    .statement()
    .await
    .map(drop)
}

/// Closes the paths to `service` that `operation` holds.
pub async fn close(operation: Uuid, service: &str) -> Result<()> {
    sql("DELETE FROM firewall_held_paths WHERE operation_id = ?1 AND service = ?2 AND unfinished_id IS NULL")?
        .bind(operation.to_string())
        .bind(service)
        .delete()
        .await?;
    Ok(())
}

/// Ends everything that `operation` holds, in the transaction that ends it. What it left unfinished keeps its own paths.
pub(super) async fn end(operation: Uuid) -> Result<()> {
    sql("DELETE FROM firewall_held_paths WHERE operation_id = ?1 AND unfinished_id IS NULL")?
        .bind(operation.to_string())
        .delete()
        .await?;
    Ok(())
}

/// Ends, at a start, what is left of Operations that ended already. An earlier release, which served after a rollback, ends an
/// Operation and knows nothing of its paths. One that a database restore ended has no `finished_at` yet: its own release ends
/// its paths ([`super::mark_restored_operation_released`]). An earlier release can also have settled a listener without its paths.
pub async fn end_left() -> Result<()> {
    for left in [
        "DELETE FROM firewall_held_paths WHERE unfinished_id IS NULL AND NOT EXISTS (
             SELECT 1 FROM operations o WHERE o.id = operation_id AND o.finished_at IS NULL)",
        "DELETE FROM instance_unfinished_environments WHERE side IS NOT NULL AND NOT EXISTS (
             SELECT 1 FROM websocket_unresolved_listeners u
             WHERE u.instance_id = instance_unfinished_environments.instance_id
             AND u.side = instance_unfinished_environments.side)",
    ] {
        sql(left)?.delete().await?;
    }
    Ok(())
}

/// What an attachment gives an Instance, by the identity of its own record: a name or an address can be another one's too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attached {
    Database(i64),
    WebsocketApp(i64),
}

impl Attached {
    /// Its `database_connection_id` and `websocket_app_id`.
    const fn ids(self) -> (Option<i64>, Option<i64>) {
        match self {
            Self::Database(id) => (Some(id), None),
            Self::WebsocketApp(id) => (None, Some(id)),
        }
    }
}

/// What one side of an Instance may have got from a change that failed.
#[derive(Clone, Serialize, Deserialize)]
pub struct Written {
    pub side: Side,
    /// The keys and values in its `.env`. Secrets.
    pub values: Map<String, Value>,
    /// Where it reaches Reverb's listener, when the change gave it one.
    pub listener: Option<String>,
}

/// An environment that a change may have written before it failed.
pub struct Unfinished {
    id: i64,
    /// None for a change of what is attached already.
    pub attached: Option<Attached>,
    pub written: Vec<Written>,
}

/// Records, before the first order that writes it, what `operation` may leave `written` on each side of `instance`, to attach
/// `attached`. `openings` are the paths that they need, which outlive the Operation with this record. It gets its own of each, so
/// neither the end of the Operation nor that of another unfinished environment closes them. Answers the record's id.
pub async fn begin(
    operation: Uuid,
    instance: i64,
    attached: Option<Attached>,
    written: &[Written],
    openings: &[Opening],
) -> Result<i64> {
    insert(operation, instance, None, attached, written, openings).await
}

async fn insert(
    operation: Uuid,
    instance: i64,
    side: Option<Side>,
    attached: Option<Attached>,
    written: &[Written],
    openings: &[Opening],
) -> Result<i64> {
    let (database, app) = attached.map_or((None, None), Attached::ids);
    let written = sealed(written).await?;
    super::transaction(async |_| {
        let id = sql(
            "INSERT INTO instance_unfinished_environments
                 (operation_id, instance_id, database_connection_id, websocket_app_id, written, created_at, side)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
        )?
        .bind(operation.to_string())
        .bind(instance)
        .bind(database)
        .bind(app)
        .bind(&written)
        .bind(ts(Utc::now()))
        .bind(side.map(Side::as_str))
        .scalar::<i64>()
        .await?
        .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        for opening in openings {
            open(operation, opening, Some(id)).await?;
        }
        Ok(id)
    })
    .await
}

/// Keeps `openings`, the ways of the unresolved `side` of `instance` to every listener that it may have, past `operation`. In
/// the transaction that puts the side in doubt, before the order goes out. Answers what [`abandon`] takes back when the order
/// never started. None when the side keeps all of them already.
pub(super) async fn keep_listeners(
    operation: Uuid,
    instance: i64,
    side: Side,
    openings: &[Opening],
) -> Result<Option<i64>> {
    let kept = sql(
        "SELECT n.name, c.name, p.service, p.zone, p.port, p.protocol, p.path
         FROM firewall_held_paths p JOIN nodes n ON n.id = p.node LEFT JOIN nodes c ON c.id = p.consumer_node
         JOIN instance_unfinished_environments u ON u.id = p.unfinished_id
         WHERE u.instance_id = ?1 AND u.side = ?2",
    )?
    .bind(instance)
    .bind(side.as_str())
    .select()
    .await?;
    let kept: Vec<_> = kept.iter().map(opening).collect::<Result<_>>()?;
    if openings.iter().all(|opening| kept.contains(opening)) {
        return Ok(None);
    }
    let id = insert(operation, instance, Some(side), None, &[], openings).await?;
    Ok(Some(id))
}

/// The listener of `side` is certain again, so its record alone says which one it needs. In the transaction that records it.
pub(super) async fn settle_listeners(instance: i64, side: Side) -> Result<()> {
    sql("DELETE FROM instance_unfinished_environments WHERE instance_id = ?1 AND side = ?2")?
        .bind(instance)
        .bind(side.as_str())
        .delete()
        .await?;
    Ok(())
}

/// `written` as its column stores it. An error quotes no value.
async fn sealed(written: &[Written]) -> Result<Encrypted<Value>> {
    let written = serde_json::to_value(written)
        .map_err(|_| laravel::Error::msg("an unfinished environment does not serialize"))?;
    encrypt(written).await
}

/// What is recorded as unfinished under `id` did not happen after all. Its paths go with it (`ON DELETE CASCADE`), and those that the
/// Operation holds end with that.
pub async fn abandon(id: i64) -> Result<()> {
    sql("DELETE FROM instance_unfinished_environments WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}

/// What unfinished attachments may have left on the sides of `instance`, the oldest first.
pub async fn unfinished(instance: i64) -> Result<Vec<Unfinished>> {
    sql("SELECT id, database_connection_id, websocket_app_id, written FROM instance_unfinished_environments
         WHERE instance_id = ?1 AND side IS NULL ORDER BY id")?
        .bind(instance)
        .select()
        .await?
        .iter()
        .map(|r| {
            let written = r.try_get::<Encrypted<Value>>(3)?.into_inner();
            // The message of the error would quote a value.
            let written = serde_json::from_value(written)
                .map_err(|_| laravel::Error::msg("an unfinished environment does not read"))?;
            let database = r.try_get::<Option<i64>>(1)?.map(Attached::Database);
            let app = r.try_get::<Option<i64>>(2)?.map(Attached::WebsocketApp);
            Ok(Unfinished {
                id: r.try_get(0)?,
                attached: database.or(app),
                written,
            })
        })
        .collect()
}

/// An unfinished environment as the web side of its Instance has it on another node, with the paths it needs from there.
pub struct Carried {
    pub unfinished: Unfinished,
    pub openings: Vec<Opening>,
}

/// The web side of `instance` moved away from the node `from`. Of its unfinished environments the `carried` ones go on in its file on
/// the new node. Nothing is left of any other one there. A worker keeps what is its own: its file did not move. In the transaction that
/// moves the Instance.
pub async fn move_web(instance: i64, from: &str, carried: &[Carried]) -> Result<()> {
    for mut environment in unfinished(instance).await? {
        let id = environment.id;
        let operation: Option<String> =
            sql("SELECT operation_id FROM instance_unfinished_environments WHERE id = ?1")?
                .bind(id)
                .scalar()
                .await?;
        let operation = operation
            .and_then(|operation| operation.parse().ok())
            .ok_or_else(|| laravel::Error::msg("an unfinished environment names no Operation"))?;
        environment.written.retain(|side| side.side != Side::Web);
        sql("DELETE FROM firewall_held_paths WHERE unfinished_id = ?1 AND consumer_node = (SELECT id FROM nodes WHERE name = ?2)")?
            .bind(id)
            .bind(from)
            .delete()
            .await?;
        if let Some(moved) = carried.iter().find(|moved| moved.unfinished.id == id) {
            let written = moved.unfinished.written.iter().cloned();
            environment.written.extend(written);
            for opening in &moved.openings {
                open(operation, opening, Some(id)).await?;
            }
        }
        record(&environment).await?;
    }
    Ok(())
}

/// Records what is still `written` of an unfinished environment. One without any value is finished.
async fn record(environment: &Unfinished) -> Result<()> {
    let mut sides = environment.written.iter();
    if sides.all(|side| side.values.is_empty()) {
        return abandon(environment.id).await;
    }
    sql("UPDATE instance_unfinished_environments SET written = ?2 WHERE id = ?1")?
        .bind(environment.id)
        .bind(&sealed(&environment.written).await?)
        .update()
        .await?;
    Ok(())
}

/// The Instances whose apps may use `attached` because an attachment of it failed on its way. It must stay as long as one does:
/// only a detach that names it takes it out again.
pub async fn left_in(attached: Attached) -> Result<Vec<i64>> {
    let (database, app) = attached.ids();
    sql(
        "SELECT DISTINCT instance_id FROM instance_unfinished_environments
         WHERE database_connection_id = ?1 OR websocket_app_id = ?2 ORDER BY 1",
    )?
    .bind(database)
    .bind(app)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// A change of `instance` wrote or removed `keys` on every side, so nothing unfinished is left of them. An environment without any
/// other key is finished, and its paths go. In the transaction that records the change.
pub async fn settle(instance: i64, keys: &[&str]) -> Result<()> {
    for mut environment in unfinished(instance).await? {
        let mut left = environment
            .written
            .iter()
            .flat_map(|side| side.values.keys());
        if !left.any(|key| keys.contains(&key.as_str())) {
            continue;
        }
        for side in &mut environment.written {
            side.values.retain(|key, _| !keys.contains(&key.as_str()));
        }
        record(&environment).await?;
    }
    Ok(())
}
