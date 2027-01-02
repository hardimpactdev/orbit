//! Over which transport each order goes ([`Transport`]), while the fleet moves from NATS to the message bus.
//!
//! An order keeps the transport it was first sent over: every retry, wait and cancellation goes there too, also after a
//! restart of the Hub, and never to the other one. A node keeps its results per order, but only what reaches it can be
//! recognized, so an order that waits on one transport and goes out on the other could run twice.

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use orbit_proto::ActionResult;
use uuid::Uuid;

use super::{Result, sql};
use crate::node_id::NodeId;
use crate::presence::Transport;

const NATS: &str = "nats";
const BUS: &str = "bus";

const fn saved_as(transport: Transport) -> &'static str {
    match transport {
        Transport::Nats => NATS,
        Transport::Bus => BUS,
    }
}

fn read_transport(saved: &str) -> Transport {
    // The table takes no other text.
    match saved {
        BUS => Transport::Bus,
        _ => Transport::Nats,
    }
}

/// The Operation that the order `id` names (`<operation>.<kind>.<step>`). Any other id is made for one send and never sent
/// again after a restart.
fn operation(id: &str) -> Option<Uuid> {
    let (operation, _) = id.split_once('.')?;
    operation.parse().ok()
}

/// The transport of the order `id` for `node`. The first call decides it and saves it, so call this before anything is sent.
///
/// - An order of an Operation from a Hub that saved no transports stays on NATS, where it may have gone already.
/// - A new one takes the transport that reaches the node now (`reached`, [`crate::presence::Presence::transport`]).
/// - While none does, it takes the one the node's last order took: a node that moved to the bus comes back there, and the Hub
///   sends orders before it finds the bus after its own start. NATS for a node without any.
///
/// # Errors
/// The records cannot be read or written, or `node` is not in them. Nothing may be sent then.
pub async fn pin(id: &str, node: &str, reached: Option<Transport>) -> Result<Transport> {
    // One statement decides, so of two calls at once the second finds what the first one saved. The update changes nothing: without
    // one, a transport that was saved before would not come back.
    let saved = sql("INSERT INTO order_transports (order_id, node, transport) VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), CASE
             WHEN ?3 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM operations WHERE id = ?3 AND orders_pinned = 1)
             THEN 'nats'
             ELSE coalesce(?4,
                 (SELECT transport FROM order_transports WHERE node = (SELECT id FROM nodes WHERE name = ?2) ORDER BY rowid DESC LIMIT 1),
                 'nats')
             END)
         ON CONFLICT (order_id, node) DO UPDATE SET transport = order_transports.transport RETURNING transport")?
    .bind(id)
    .bind(node)
    .bind(operation(id).map(|id| id.to_string()))
    .bind(reached.map(saved_as))
    .scalar::<String>()
    .await?;
    let missing = || laravel::Error::msg(format!("the transport of order {id} is not saved"));
    saved.as_deref().map(read_transport).ok_or_else(missing)
}

/// What [`pin_and_begin`] saved, or found.
#[derive(Debug, Clone, PartialEq)]
pub struct PinAndBegin {
    pub transport: Transport,
    /// On the bus, whether the order's parameters may be secret now, or may have been when it was sent before.
    pub secrets: bool,
    /// The order ended with it, and is not sent again.
    pub receipt: Option<ActionResult>,
}

/// [`pin`] and, for an order on the bus, [`begin`], in one statement: what goes out next is either all in the records or not at all.
/// An order on NATS, also one that was pinned there before, is only pinned. `node_name` must still be the name of the node
/// `node_id`, as whoever settles the order finds it by that.
///
/// The caller runs it in the transaction in which it makes the order ready, so nothing stays of an order that cannot be sent.
///
/// # Errors
/// The records cannot be read or written, the receipt is malformed, or no node `node_id` has that name. Nothing may be sent then.
pub async fn pin_and_begin(
    id: &str,
    node_id: NodeId,
    node_name: &str,
    reached: Option<Transport>,
    kind: &str,
    until: DateTime<Utc>,
    secrets: bool,
) -> Result<PinAndBegin> {
    // The transport in the records decides, and the one proposed now can be the other. So an update takes its values from the
    // parameters, never from `excluded`, which has those for the proposed one.
    let row = sql("WITH target AS (
             SELECT n.id AS node, CASE
                 WHEN ?4 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM operations WHERE id = ?4 AND orders_pinned = 1)
                 THEN 'nats'
                 ELSE coalesce(?5, (SELECT t.transport FROM order_transports t WHERE t.node = n.id ORDER BY t.rowid DESC LIMIT 1), 'nats')
                 END AS transport
             FROM nodes n WHERE n.id = ?2 AND n.name = ?3)
         INSERT INTO order_transports (order_id, node, transport, kind, unfinished_until, secrets)
         SELECT ?1, node, transport, CASE transport WHEN 'bus' THEN ?6 END, CASE transport WHEN 'bus' THEN ?7 END,
             CASE transport WHEN 'bus' THEN ?8 ELSE 0 END
         FROM target WHERE true
         ON CONFLICT (order_id, node) DO UPDATE SET
             kind = CASE WHEN order_transports.transport = 'bus' AND order_transports.receipt IS NULL
                 THEN ?6 ELSE order_transports.kind END,
             unfinished_until = CASE WHEN order_transports.transport <> 'bus' THEN order_transports.unfinished_until
                 WHEN order_transports.receipt IS NULL THEN max(coalesce(order_transports.unfinished_until, 0), ?7) END,
             secrets = CASE order_transports.transport WHEN 'bus' THEN max(order_transports.secrets, ?8)
                 ELSE order_transports.secrets END
         RETURNING transport, secrets, receipt")?
    .bind(id)
    .bind(node_id.to_string())
    .bind(node_name)
    .bind(operation(id).map(|id| id.to_string()))
    .bind(reached.map(saved_as))
    .bind(kind)
    .bind(until.timestamp())
    .bind(secrets)
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg(format!("node {node_name} not found")))?;
    Ok(PinAndBegin {
        transport: read_transport(&row.try_get::<String>(0)?),
        secrets: row.try_get(1)?,
        receipt: read_receipt(id, row.try_get(2)?)?,
    })
}

/// The transport that [`pin`] saved for the order `id` of `node`; none when it was never sent.
///
/// # Errors
/// The records cannot be read.
pub async fn pinned(id: &str, node: &str) -> Result<Option<Transport>> {
    let saved = sql("SELECT transport FROM order_transports WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id)
        .bind(node)
        .scalar::<String>()
        .await?;
    Ok(saved.as_deref().map(read_transport))
}

/// How long an order on the bus counts as unfinished after its time was over, when its node never says what became of it. NATS
/// forgets an order it still holds after a day too.
const FORGOTTEN: TimeDelta = TimeDelta::hours(24);

/// An order on the message bus of which the Hub does not know that it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfinished {
    pub id: String,
    pub node: String,
    /// When the node must not begin it any more, in Unix seconds.
    pub until: i64,
}

/// Notes, before the pinned order `id` goes out over the bus, that `node` may begin it until `until`. `secrets`: its
/// parameters may be secret. Answers whether they are now, or were when it was sent before: the node may answer for either.
/// An order that has its receipt ([`store_receipt`]) ended, and stays so.
///
/// # Errors
/// The records cannot be written, or the order is not pinned. Nothing may be sent then.
pub async fn begin(
    id: &str,
    node: &str,
    kind: &str,
    until: DateTime<Utc>,
    secrets: bool,
) -> Result<bool> {
    let held = sql("UPDATE order_transports
         SET unfinished_until = CASE WHEN receipt IS NULL THEN max(coalesce(unfinished_until, 0), ?3) END,
             secrets = max(secrets, ?4), kind = CASE WHEN receipt IS NULL THEN ?5 ELSE kind END
         WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND transport = 'bus' RETURNING secrets")?
    .bind(id)
    .bind(node)
    .bind(until.timestamp())
    .bind(secrets)
    .bind(kind)
    .scalar::<bool>()
    .await?;
    held.ok_or_else(|| laravel::Error::msg(format!("order {id} is not pinned to the message bus")))
}

/// Whether `node` is known from the bus: its last order went there, or it got a certificate for it after `since`.
///
/// # Errors
/// The records cannot be read.
pub async fn known_on_bus(node: &str, since: DateTime<Utc>) -> Result<bool> {
    let known = sql(
        "SELECT coalesce(n.bus_certified_at >= ?2, 0) OR coalesce((SELECT t.transport = 'bus'
             FROM order_transports t WHERE t.node = n.id ORDER BY t.rowid DESC LIMIT 1), 0)
         FROM nodes n WHERE n.name = ?1",
    )?
    .bind(node)
    .bind(since.to_rfc3339_opts(SecondsFormat::Micros, true))
    .scalar::<bool>()
    .await?;
    Ok(known.unwrap_or(false))
}

/// What the records know of an order that was sent over the bus.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sent {
    /// Its action.
    pub kind: Option<String>,
    /// It never held anything that may be secret.
    pub plain: bool,
}

/// What the order `id` of `node` was. One that the records do not know may have held a secret.
///
/// # Errors
/// The records cannot be read.
pub async fn sent(id: &str, node: &str) -> Result<Sent> {
    let row = sql("SELECT kind, secrets FROM order_transports WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id)
        .bind(node)
        .select_one()
        .await?;
    let sent = row.map(|row| {
        let (kind, secrets): (Option<String>, bool) = (row.try_get(0)?, row.try_get(1)?);
        let plain = kind.is_some() && !secrets;
        Ok::<_, laravel::Error>(Sent { kind, plain })
    });
    Ok(sent.transpose()?.unwrap_or_default())
}

/// Notes that the order `id` of `node` ended, or never begins. With `until`, only if it was not sent again since.
///
/// # Errors
/// The records cannot be written.
pub async fn ended(id: &str, node: &str, until: Option<i64>) -> Result<()> {
    sql("UPDATE order_transports SET unfinished_until = NULL
         WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND (?3 IS NULL OR unfinished_until = ?3)")?
    .bind(id)
    .bind(node)
    .bind(until)
    .statement()
    .await?;
    Ok(())
}

/// Stores `result` as the receipt of the order `id` that `node` got over the bus as a `kind`, which ended with it. The first one
/// counts for good, and the same one may come again at any time. Answers whether the records have it now: not for an order that
/// `node` never got so, nor for one that has another receipt, and nothing changes then.
///
/// The first one must come while somebody still counts on it: the order is unfinished ([`close`]), its Operation has not ended, and a
/// `node.remove` still holds its claim on the node ([`super::node_removal`]). After that the node is one of the fleet again, and a
/// node that heard of a receipt would leave it all the same. One statement decides all of that.
///
/// # Errors
/// The records cannot be written. They are as before then.
pub async fn store_receipt(
    id: &str,
    node: &str,
    kind: &str,
    result: &ActionResult,
) -> Result<bool> {
    let receipt = serde_json::to_string(result)
        .map_err(|_| laravel::Error::msg(format!("the receipt of order {id} is no JSON")))?;
    let stored = sql("UPDATE order_transports SET receipt = ?3, unfinished_until = NULL
         WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND transport = 'bus' AND kind = ?4
             AND (receipt = ?3 OR (receipt IS NULL AND unfinished_until IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM operations o WHERE o.id = ?5 AND (o.status NOT IN ('queued', 'running')
                     OR (o.kind = 'node.remove'
                         AND NOT EXISTS (SELECT 1 FROM node_removals r WHERE r.node = order_transports.node))))))")?
    .bind(id)
    .bind(node)
    .bind(receipt)
    .bind(kind)
    .bind(operation(id).map(|id| id.to_string()))
    .update()
    .await?;
    Ok(stored > 0)
}

/// The receipt of the order `id` of `node`, if [`store_receipt`] has stored one.
///
/// # Errors
/// The records cannot be read.
pub async fn receipt(id: &str, node: &str) -> Result<Option<ActionResult>> {
    let receipt = sql("SELECT receipt FROM order_transports
         WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND receipt IS NOT NULL")?
    .bind(id)
    .bind(node)
    .scalar::<String>()
    .await?;
    read_receipt(id, receipt)
}

fn read_receipt(id: &str, receipt: Option<String>) -> Result<Option<ActionResult>> {
    // The parser's own words may quote it.
    let malformed = |_| laravel::Error::msg(format!("the receipt of order {id} is malformed"));
    receipt
        .map(|receipt| serde_json::from_str(&receipt).map_err(malformed))
        .transpose()
}

/// Gives up waiting for the order `id` of `node`, unless it has its receipt, which it answers then. Otherwise [`store_receipt`] takes
/// none any more, until the order is sent again ([`pin_and_begin`]). One statement decides between the two.
///
/// # Errors
/// The records cannot be written, or the receipt is malformed.
pub async fn close(id: &str, node: &str) -> Result<Option<ActionResult>> {
    let receipt = sql("UPDATE order_transports SET unfinished_until = NULL
         WHERE order_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND transport = 'bus' RETURNING receipt")?
    .bind(id)
    .bind(node)
    .scalar::<Option<String>>()
    .await?;
    read_receipt(id, receipt.flatten())
}

/// Notes that every order with a receipt ended. Only a Hub from before the receipts can have noted otherwise, when it sent one
/// again.
///
/// # Errors
/// The records cannot be written.
pub async fn settle_receipts() -> Result<()> {
    sql("UPDATE order_transports SET unfinished_until = NULL WHERE unfinished_until IS NOT NULL AND receipt IS NOT NULL")?
        .statement()
        .await?;
    Ok(())
}

/// The orders on the bus that may still run, or begin, at `now`. The records keep them whoever waited for them, also while the
/// Hub is stopped.
///
/// # Errors
/// The records cannot be read.
pub async fn unfinished(now: DateTime<Utc>) -> Result<Vec<Unfinished>> {
    sql(
        "SELECT order_id, (SELECT name FROM nodes WHERE id = node), unfinished_until FROM order_transports WHERE unfinished_until > ?1",
    )?
    .bind((now - FORGOTTEN).timestamp())
    .select()
    .await?
    .iter()
    .map(|row| {
        Ok(Unfinished {
            id: row.try_get(0)?,
            node: row.try_get(1)?,
            until: row.try_get(2)?,
        })
    })
    .collect()
}

/// An order of an Operation that may still run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub id: String,
    pub node: String,
    pub transport: Transport,
    /// Its action.
    pub kind: String,
    /// On the bus, when the node must not begin it any more, in Unix seconds.
    pub until: i64,
}

/// The orders of `operation` of which the records do not know that they ended. NATS tells them of none, so each one there
/// counts.
///
/// # Errors
/// The records cannot be read.
pub async fn open(operation: Uuid) -> Result<Vec<Open>> {
    // The ids that start with the Operation and a dot: '/' comes right after '.'.
    sql(
        "SELECT order_id, (SELECT name FROM nodes WHERE id = node), transport, coalesce(kind, ''), coalesce(unfinished_until, 0)
         FROM order_transports
         WHERE order_id > ?1 || '.' AND order_id < ?1 || '/' AND (transport = 'nats' OR unfinished_until IS NOT NULL)
         ORDER BY rowid",
    )?
    .bind(operation.to_string())
    .select()
    .await?
    .iter()
    .map(|row| {
        Ok(Open {
            id: row.try_get(0)?,
            node: row.try_get(1)?,
            transport: read_transport(&row.try_get::<String>(2)?),
            kind: row.try_get(3)?,
            until: row.try_get(4)?,
        })
    })
    .collect()
}

/// Whether an order of `operation` may have reached `node`: one was about to go out ([`pin`]), whatever became of it. An Operation
/// from a Hub that saved no transports may have sent one that nothing tells of. An order that brings a firewall up to date
/// alone is no Operation's.
///
/// # Errors
/// The records cannot be read.
pub async fn may_have_reached(operation: Uuid, node: &str) -> Result<bool> {
    let reached = sql(
        "SELECT NOT EXISTS (SELECT 1 FROM operations WHERE id = ?1 AND orders_pinned = 1)
             OR EXISTS (SELECT 1 FROM order_transports WHERE order_id > ?1 || '.' AND order_id < ?1 || '/'
                 AND node = (SELECT id FROM nodes WHERE name = ?2))",
    )?
    .bind(operation.to_string())
    .bind(node)
    .scalar::<bool>()
    .await?;
    Ok(reached.unwrap_or(true))
}

/// Whether an Operation that has not ended sent an order to `node` over NATS. It may send it again, or go on with what it left.
///
/// # Errors
/// The records cannot be read.
pub async fn open_on_nats(node: NodeId) -> Result<bool> {
    let open = sql("SELECT EXISTS (SELECT 1 FROM order_transports t
             JOIN operations o ON o.id = substr(t.order_id, 1, instr(t.order_id, '.') - 1)
             WHERE t.node = ?1 AND t.transport = 'nats' AND o.status IN ('queued', 'running'))")?
    .bind(node.to_string())
    .scalar::<bool>()
    .await?;
    Ok(open.unwrap_or(false))
}

/// How many of [`unfinished`] are for `node`.
///
/// # Errors
/// The records cannot be read.
pub async fn unfinished_on(node: &str, now: DateTime<Utc>) -> Result<u64> {
    let orders = unfinished(now).await?;
    Ok(orders.iter().filter(|order| order.node == node).count() as u64)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{db, operations};

    const MIGRATION: &str = "2026_12_28_990000_order_transports";
    const ON_NATS: Option<Transport> = Some(Transport::Nats);
    const ON_BUS: Option<Transport> = Some(Transport::Bus);

    async fn node(name: &str) {
        db::insert_node(name, name, &[], Utc::now()).await.unwrap();
    }

    async fn order() -> String {
        let op = operations::record("n1", "instance.create", json!({}));
        operations::first_order_id(op.await.unwrap().id, "ping")
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_first_send_decides_for_good(_app: laravel::Application) {
        node("n1").await;
        node("n2").await;
        for (first, then) in [(ON_BUS, ON_NATS), (ON_NATS, ON_BUS)] {
            for id in [order().await, format!("firewall-{}", Uuid::new_v4())] {
                let pinned = pin(&id, "n1", first).await.unwrap();
                assert_eq!(Some(pinned), first);
                for later in [then, None, first] {
                    assert_eq!(pin(&id, "n1", later).await.unwrap(), pinned);
                }
                // The same id for another node is another order.
                assert_eq!(Some(pin(&id, "n2", then).await.unwrap()), then);
            }
        }
        let id = order().await;
        let calls = (0..20).map(|n| pin(&id, "n1", if n % 2 == 0 { ON_BUS } else { ON_NATS }));
        let pinned = futures::future::try_join_all(calls).await.unwrap();
        assert!(pinned.iter().all(|transport| *transport == pinned[0]));

        assert!(pin(&id, "stranger", ON_BUS).await.is_err(), "nothing saved");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_for_a_node_nobody_reaches_goes_where_the_last_one_went(
        _app: laravel::Application,
    ) {
        node("n1").await;
        node("n2").await;
        assert_eq!(
            pin(&order().await, "n1", None).await.unwrap(),
            Transport::Nats
        );
        for transport in [Transport::Bus, Transport::Nats, Transport::Bus] {
            pin(&order().await, "n1", Some(transport)).await.unwrap();
            assert_eq!(pin(&order().await, "n1", None).await.unwrap(), transport);
        }
        assert_eq!(
            pin(&order().await, "n2", None).await.unwrap(),
            Transport::Nats
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_is_known_from_the_bus_by_its_last_order_or_a_fresh_certificate(
        _app: laravel::Application,
    ) {
        node("n1").await;
        let now = Utc::now();
        let day = now - TimeDelta::hours(24);
        assert!(!known_on_bus("n1", day).await.unwrap() && !known_on_bus("x", day).await.unwrap());
        for (transport, known) in [(ON_NATS, false), (ON_BUS, true), (ON_NATS, false)] {
            pin(&order().await, "n1", transport).await.unwrap();
            assert_eq!(known_on_bus("n1", day).await.unwrap(), known);
        }
        db::set_nats_key("n1", "key").await.unwrap();
        for (at, known) in [(day - TimeDelta::seconds(1), false), (now, true)] {
            assert!(
                db::bus_access::certified("n1", "key", None, at)
                    .await
                    .unwrap()
            );
            assert_eq!(known_on_bus("n1", day).await.unwrap(), known);
        }
    }

    /// An Operation runs while the Hub is updated. Its orders may be under way already, and nothing says so.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_from_before_the_migration_stays_on_nats(_app: laravel::Application) {
        // It runs after those of the bus link and of the tasks extension, which this crate does not have.
        let names = sql("SELECT migration FROM migrations ORDER BY migration").unwrap();
        let names = names.select().await.unwrap();
        let names: Vec<String> = names.iter().map(|row| row.try_get(0).unwrap()).collect();
        let at = |name: &str| names.iter().position(|other| other == name).unwrap();
        assert!(at("2026_12_28_970000_node_bus_certificates") < at(MIGRATION));
        assert!("2026_12_27_950001" < MIGRATION);

        node("n1").await;
        let sent = order().await;
        for statement in [
            "DROP TABLE order_transports",
            "ALTER TABLE operations DROP COLUMN orders_pinned",
            "DELETE FROM migrations WHERE migration IN ('2026_12_28_990000_order_transports', '2027_01_01_120000_order_receipts')",
        ] {
            sql(statement).unwrap().statement().await.unwrap();
        }
        laravel::db::migrate().await.unwrap();
        // The node is on the bus by now, and its other orders go there.
        assert_eq!(
            pin(&order().await, "n1", ON_BUS).await.unwrap(),
            Transport::Bus
        );
        for reached in [ON_BUS, None, ON_BUS] {
            assert_eq!(pin(&sent, "n1", reached).await.unwrap(), Transport::Nats);
        }
        // So does one whose Operation the records do not have.
        let gone = operations::first_order_id(Uuid::new_v4(), "ping");
        assert_eq!(pin(&gone, "n1", ON_BUS).await.unwrap(), Transport::Nats);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_on_the_bus_is_unfinished_until_somebody_knows_that_it_ended(
        _app: laravel::Application,
    ) {
        node("n1").await;
        let now = Utc::now();
        let (id, nats) = (order().await, order().await);
        pin(&id, "n1", ON_BUS).await.unwrap();
        pin(&nats, "n1", ON_NATS).await.unwrap();
        assert!(
            begin(&nats, "n1", "ping", now, false).await.is_err(),
            "it is on NATS"
        );
        assert_eq!(
            unfinished_on("n1", now).await.unwrap(),
            0,
            "nothing was sent"
        );
        assert!(!begin(&id, "n1", "ping", now, false).await.unwrap());
        let plain = Sent {
            kind: Some("ping".into()),
            plain: true,
        };
        assert_eq!(sent(&id, "n1").await.unwrap(), plain);
        assert_eq!(sent("op.x.0", "n1").await.unwrap(), Sent::default());
        assert!(
            begin(&id, "n1", "ping", now + TimeDelta::hours(1), true)
                .await
                .unwrap()
        );
        assert!(begin(&id, "n1", "ping", now, false).await.unwrap());
        assert!(!sent(&id, "n1").await.unwrap().plain, "it held one once");
        let until = (now + TimeDelta::hours(1)).timestamp();
        let open = Unfinished {
            id: id.clone(),
            node: "n1".into(),
            until,
        };
        assert_eq!(unfinished(now).await.unwrap(), [open]);
        ended(&id, "n1", Some(until - 1)).await.unwrap();
        assert_eq!(
            unfinished_on("n1", now).await.unwrap(),
            1,
            "it was sent again"
        );
        let late = now + TimeDelta::hours(1) + FORGOTTEN;
        assert_eq!(
            unfinished_on("n1", late - TimeDelta::seconds(1))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            unfinished_on("n1", late + TimeDelta::seconds(1))
                .await
                .unwrap(),
            0
        );
        ended(&id, "n1", None).await.unwrap();
        assert_eq!(unfinished_on("n1", now).await.unwrap(), 0);
        assert!(begin(&id, "n1", "ping", now, false).await.unwrap());
        assert_eq!(unfinished_on("n1", now).await.unwrap(), 1);
    }

    /// The first receipt of an order that its node got over the bus counts, and the order is over from then on.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_receipt_is_stored_once_and_ends_its_order_for_good(_app: laravel::Application) {
        const REMOVE: &str = orbit_proto::action::NODE_REMOVE;
        node("n1").await;
        node("n2").await;
        let now = Utc::now();
        let [id, nats, ping, unsent] = [order().await, order().await, order().await, order().await];
        for (id, transport) in [
            (&id, ON_BUS),
            (&nats, ON_NATS),
            (&ping, ON_BUS),
            (&unsent, ON_BUS),
        ] {
            pin(id, "n1", transport).await.unwrap();
        }
        begin(&id, "n1", REMOVE, now, true).await.unwrap();
        begin(&ping, "n1", "ping", now, false).await.unwrap();
        let result = |output: &str| ActionResult::success(Uuid::nil(), json!({"unit": output}));
        let (first, other) = (result("first"), result("other"));
        let store = async |id: &str, node: &str, result: &ActionResult| {
            store_receipt(id, node, REMOVE, result).await.unwrap()
        };
        for (id, node) in [
            (&nats, "n1"),
            (&ping, "n1"),
            (&unsent, "n1"),
            (&id, "n2"),
            (&id, "x"),
        ] {
            assert!(!store(id, node, &first).await, "{id} {node}");
            assert_eq!(receipt(id, node).await.unwrap(), None);
        }
        assert_eq!(unfinished_on("n1", now).await.unwrap(), 2);

        assert!(store(&id, "n1", &first).await);
        for (again, same) in [(&other, false), (&first, true), (&other, false)] {
            assert_eq!(store(&id, "n1", again).await, same);
            assert_eq!(receipt(&id, "n1").await.unwrap().as_ref(), Some(&first));
        }
        assert_eq!(receipt(&id, "n2").await.unwrap(), None);
        // Sent again, also as something else, it stays what it was.
        for kind in [REMOVE, "ping"] {
            assert!(begin(&id, "n1", kind, now, false).await.unwrap());
            let orders = unfinished(now).await.unwrap();
            assert!(matches!(&*orders, [order] if order.id == ping));
        }
        assert_eq!(sent(&id, "n1").await.unwrap().kind.as_deref(), Some(REMOVE));

        // The Hub before the receipts sent it once more.
        sql("UPDATE order_transports SET unfinished_until = ?1")
            .unwrap()
            .bind(now.timestamp())
            .statement()
            .await
            .unwrap();
        settle_receipts().await.unwrap();
        let orders = unfinished(now).await.unwrap();
        assert!(orders.iter().all(|order| order.id != id), "{orders:?}");
        assert!(orders.iter().any(|order| order.id == ping), "{orders:?}");

        sql("UPDATE order_transports SET receipt = '\"synthetic-hunter2\"' WHERE receipt IS NOT NULL")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let error = receipt(&id, "n1").await.unwrap_err();
        assert!(!format!("{error} {error:?}").contains("synthetic-hunter2"));
    }

    /// Whoever gives up on an order takes its receipt if there is one, and no first one comes later. The same order sent again takes one.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_that_was_given_up_takes_no_first_receipt(_app: laravel::Application) {
        const REMOVE: &str = orbit_proto::action::NODE_REMOVE;
        node("n1").await;
        let now = Utc::now();
        let result = ActionResult::success(Uuid::nil(), json!({}));
        let id = order().await;
        pin(&id, "n1", ON_BUS).await.unwrap();
        let store = async || store_receipt(&id, "n1", REMOVE, &result).await.unwrap();
        for _ in 0..2 {
            begin(&id, "n1", REMOVE, now, false).await.unwrap();
            assert_eq!(close(&id, "n1").await.unwrap(), None);
            assert_eq!(unfinished_on("n1", now).await.unwrap(), 0);
            assert!(!store().await);
            assert_eq!(receipt(&id, "n1").await.unwrap(), None);
        }
        begin(&id, "n1", REMOVE, now, false).await.unwrap();
        assert!(store().await);
        assert_eq!(close(&id, "n1").await.unwrap().as_ref(), Some(&result));
        assert!(store().await, "the same one still counts");
    }

    /// A first receipt needs somebody who counts on it. One that is stored stays confirmed whatever became of the Operation.
    #[laravel::test(app = crate::testing::testing)]
    async fn only_a_removal_under_way_takes_a_first_receipt(_app: laravel::Application) {
        const REMOVE: &str = orbit_proto::action::NODE_REMOVE;
        node("n1").await;
        let now = Utc::now();
        let result = ActionResult::success(Uuid::nil(), json!({}));
        let removal = db::node_removal::claim("n1", false, now);
        assert_eq!(removal.await.unwrap(), None);
        for (kind, claims) in [("node.remove", true), ("node.agent_remove", false)] {
            let op = operations::record("n1", kind, json!({})).await.unwrap().id;
            let id = operations::first_order_id(op, REMOVE);
            pin(&id, "n1", ON_BUS).await.unwrap();
            begin(&id, "n1", REMOVE, now, false).await.unwrap();
            let store = async || store_receipt(&id, "n1", REMOVE, &result).await.unwrap();
            let status = async |status: &str| {
                sql("UPDATE operations SET status = ?2 WHERE id = ?1")
                    .unwrap()
                    .bind(op.to_string())
                    .bind(status)
                    .statement()
                    .await
                    .unwrap();
            };
            for ended in ["failed", "cancelled", "succeeded"] {
                status(ended).await;
                assert!(!store().await, "{kind} {ended}");
            }
            status("running").await;
            if claims {
                db::node_removal::release("n1").await.unwrap();
                assert!(!store().await, "{kind} gave the node back");
                let again = db::node_removal::claim("n1", false, now);
                assert_eq!(again.await.unwrap(), None);
            }
            assert_eq!(receipt(&id, "n1").await.unwrap(), None);
            assert_eq!(unfinished_on("n1", now).await.unwrap(), 1);
            assert!(store().await, "{kind}");
            db::node_removal::release("n1").await.unwrap();
            for ended in ["succeeded", "failed"] {
                status(ended).await;
                assert!(store().await, "{kind} {ended}: it has it already");
            }
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_operation_knows_its_own_orders_that_may_still_run(_app: laravel::Application) {
        node("n1").await;
        node("n2").await;
        let (id, other) = (order().await, order().await);
        let operation = operation(&id).unwrap();
        assert!(open(operation).await.unwrap().is_empty());
        let until = Utc::now() + TimeDelta::minutes(5);
        for id in [&id, &other] {
            pin(id, "n1", ON_BUS).await.unwrap();
        }
        assert!(open(operation).await.unwrap().is_empty(), "never sent");
        for id in [&id, &other] {
            begin(id, "n1", "ping", until, false).await.unwrap();
        }
        let on_bus = Open {
            id: id.clone(),
            node: "n1".into(),
            transport: Transport::Bus,
            kind: "ping".into(),
            until: until.timestamp(),
        };
        assert_eq!(open(operation).await.unwrap(), [on_bus]);
        ended(&id, "n1", None).await.unwrap();
        assert!(open(operation).await.unwrap().is_empty());
        // Nobody tells the records how an order on NATS ends.
        pin(&id, "n2", ON_NATS).await.unwrap();
        let on_nats = open(operation).await.unwrap();
        assert!(
            matches!(&*on_nats, [order] if order.node == "n2" && order.transport == Transport::Nats)
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_operation_reached_only_the_nodes_it_had_an_order_for(_app: laravel::Application) {
        node("n1").await;
        node("n2").await;
        for transport in [ON_NATS, ON_BUS] {
            let (id, other) = (order().await, order().await);
            let of = |id: &str| operation(id).unwrap();
            pin(&other, "n1", transport).await.unwrap();
            let lone = format!("firewall-{}", Uuid::new_v4());
            pin(&lone, "n1", transport).await.unwrap();
            assert!(!may_have_reached(of(&id), "n1").await.unwrap());
            pin(&id, "n1", transport).await.unwrap();
            ended(&id, "n1", None).await.unwrap();
            assert!(may_have_reached(of(&id), "n1").await.unwrap());
            assert!(!may_have_reached(of(&id), "n2").await.unwrap());
        }
        // Nothing tells what an Operation from before the records sent.
        let old = operation(&order().await).unwrap();
        sql("UPDATE operations SET orders_pinned = 0 WHERE id = ?1")
            .unwrap()
            .bind(old.to_string())
            .statement()
            .await
            .unwrap();
        assert!(may_have_reached(old, "n1").await.unwrap());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_renamed_node_keeps_its_orders_transports(_app: laravel::Application) {
        node("n1").await;
        let id = order().await;
        pin(&id, "n1", ON_BUS).await.unwrap();
        db::transaction(async |_| {
            db::node_settings::rename(db::node_ids::require("n1").await?, "n3").await
        })
        .await
        .unwrap();
        assert_eq!(pin(&id, "n3", ON_NATS).await.unwrap(), Transport::Bus);
    }

    /// The whole row of the order `id`, with its place among the orders.
    async fn row(id: &str) -> Option<String> {
        sql(
            "SELECT json_array(rowid, node, transport, kind, unfinished_until, secrets, receipt)
             FROM order_transports WHERE order_id = ?1",
        )
        .unwrap()
        .bind(id)
        .scalar::<String>()
        .await
        .unwrap()
    }

    /// Transport, action, time and secrets of the order `id`.
    async fn noted(id: &str) -> (String, Option<String>, Option<i64>, bool) {
        let row = sql(
            "SELECT transport, kind, unfinished_until, secrets FROM order_transports WHERE order_id = ?1",
        );
        let row = row.unwrap().bind(id).select_one().await.unwrap().unwrap();
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            row.try_get(2).unwrap(),
            row.try_get(3).unwrap(),
        )
    }

    async fn id_of(node: &str) -> NodeId {
        db::node_ids::require(node).await.unwrap()
    }

    const fn went(transport: Transport, secrets: bool) -> PinAndBegin {
        PinAndBegin {
            transport,
            secrets,
            receipt: None,
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_new_order_is_pinned_and_on_the_bus_begun_at_once(_app: laravel::Application) {
        node("n1").await;
        let (n1, now) = (id_of("n1").await, Utc::now());
        let at = now.timestamp();
        let send = async |id: &str, reached| {
            let begun = pin_and_begin(id, n1, "n1", reached, "ping", now, true).await;
            (begun.unwrap(), noted(id).await)
        };
        let on_bus = (
            went(Transport::Bus, true),
            ("bus".to_owned(), Some("ping".to_owned()), Some(at), true),
        );
        let on_nats = (
            went(Transport::Nats, false),
            ("nats".to_owned(), None, None, false),
        );
        // Nobody reaches the node, and it never had an order. From then on it is where the last one went.
        assert_eq!(send(&order().await, None).await, on_nats);
        for (reached, expected) in [(ON_BUS, &on_bus), (ON_NATS, &on_nats), (ON_BUS, &on_bus)] {
            for id in [order().await, format!("firewall-{}", Uuid::new_v4())] {
                assert_eq!(&send(&id, reached).await, expected);
            }
            assert_eq!(&send(&order().await, None).await, expected);
        }
        // An Operation from a Hub that saved no transports, and one that the records do not have.
        let old = order().await;
        sql("UPDATE operations SET orders_pinned = 0 WHERE id = ?1")
            .unwrap()
            .bind(operation(&old).unwrap().to_string())
            .statement()
            .await
            .unwrap();
        let gone = operations::first_order_id(Uuid::new_v4(), "ping");
        for id in [old, gone] {
            for _ in 0..2 {
                assert_eq!(send(&id, ON_BUS).await, on_nats);
            }
        }
    }

    /// The transport that is proposed for an order that has the other one changes nothing about what is saved of it.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_sent_again_keeps_its_transport_and_what_belongs_to_it(
        _app: laravel::Application,
    ) {
        node("n1").await;
        let (n1, now) = (id_of("n1").await, Utc::now());
        let later = now + TimeDelta::hours(1);
        let send = async |id: &str, reached, kind: &str, until, secrets| {
            let begun = pin_and_begin(id, n1, "n1", reached, kind, until, secrets);
            begun.await.unwrap()
        };
        let bus = |kind: &str, until: DateTime<Utc>, secrets| {
            let until = Some(until.timestamp());
            ("bus".to_owned(), Some(kind.to_owned()), until, secrets)
        };
        let rowid = async |id: &str| {
            let rowid = sql("SELECT rowid FROM order_transports WHERE order_id = ?1");
            let rowid = rowid.unwrap().bind(id).scalar::<i64>().await;
            rowid.unwrap().unwrap()
        };

        // Only pinned so far, as `stops_its_own_bus` leaves it.
        let id = order().await;
        pin(&id, "n1", ON_BUS).await.unwrap();
        pin(&order().await, "n1", ON_NATS).await.unwrap();
        let place = rowid(&id).await;
        for (reached, kind, until, secrets, expected) in [
            (ON_NATS, "ping", now, false, bus("ping", now, false)),
            (ON_NATS, "pong", later, true, bus("pong", later, true)),
            // An earlier end and harmless parameters take nothing back.
            (ON_NATS, "ping", now, false, bus("ping", later, true)),
            (None, "ping", now, false, bus("ping", later, true)),
            (ON_BUS, "ping", now, false, bus("ping", later, true)),
        ] {
            let begun = send(&id, reached, kind, until, secrets).await;
            assert_eq!(begun, went(Transport::Bus, expected.3));
            assert_eq!(noted(&id).await, expected);
        }
        ended(&id, "n1", None).await.unwrap();
        assert_eq!(unfinished_on("n1", now).await.unwrap(), 0);
        send(&id, ON_NATS, "ping", now, false).await;
        assert_eq!(noted(&id).await, bus("ping", now, true), "begun once more");
        assert_eq!(rowid(&id).await, place);

        let id = order().await;
        pin(&id, "n1", ON_NATS).await.unwrap();
        let before = row(&id).await;
        for reached in [ON_BUS, None, ON_NATS] {
            let begun = send(&id, reached, "ping", now, true).await;
            assert_eq!(begun, went(Transport::Nats, false));
            assert_eq!(row(&id).await, before);
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_with_a_receipt_is_answered_and_not_begun_again(_app: laravel::Application) {
        const REMOVE: &str = orbit_proto::action::NODE_REMOVE;
        node("n1").await;
        let (n1, now) = (id_of("n1").await, Utc::now());
        let id = format!("removal-{}", Uuid::new_v4());
        let send = async |reached, kind: &str, secrets| {
            pin_and_begin(&id, n1, "n1", reached, kind, now, secrets).await
        };
        send(ON_BUS, REMOVE, false).await.unwrap();
        let result = ActionResult::success(Uuid::nil(), json!({"unit": "orbit-agent"}));
        let stored = store_receipt(&id, "n1", REMOVE, &result).await;
        assert!(stored.unwrap());
        let before = row(&id).await;
        for reached in [ON_BUS, ON_NATS, None] {
            let begun = send(reached, "ping", false).await.unwrap();
            assert_eq!(begun.receipt.as_ref(), Some(&result));
            assert_eq!((begun.transport, begun.secrets), (Transport::Bus, false));
            assert_eq!(row(&id).await, before);
        }
        assert!(send(ON_BUS, "ping", true).await.unwrap().secrets);
        let ended = ("bus".to_owned(), Some(REMOVE.to_owned()), None, true);
        assert_eq!(noted(&id).await, ended);

        sql("UPDATE order_transports SET receipt = '\"synthetic-hunter2\"'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let error = send(ON_BUS, REMOVE, false).await.unwrap_err();
        assert!(!format!("{error} {error:?}").contains("synthetic-hunter2"));
    }

    /// Whoever settles an order finds it by the node's name, so the name must still be that node's as the order begins.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_for_a_node_that_was_renamed_meanwhile_is_not_saved(
        _app: laravel::Application,
    ) {
        node("n1").await;
        let (n1, now) = (id_of("n1").await, Utc::now());
        let id = order().await;
        let send =
            async |to, name: &str| pin_and_begin(&id, to, name, ON_BUS, "ping", now, false).await;
        db::transaction(async |_| db::node_settings::rename(n1, "n3").await)
            .await
            .unwrap();
        for next in [false, true] {
            if next {
                node("n1").await;
            }
            let error = send(n1, "n1").await.unwrap_err();
            assert!(error.to_string().contains("node n1 not found"), "{error}");
            assert_eq!(row(&id).await, None);
        }
        send(n1, "n3").await.unwrap();
        assert_eq!(unfinished_on("n3", now).await.unwrap(), 1);
        assert!(send(n1, "n1").await.is_err(), "also one that is saved");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn pinning_again_is_one_statement_that_changes_nothing(_app: laravel::Application) {
        node("n1").await;
        let id = order().await;
        begin_on_bus(&id).await;
        pin(&order().await, "n1", ON_NATS).await.unwrap();
        let before = row(&id).await;
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&count);
        laravel::db::listen(move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        for reached in [ON_NATS, None, ON_BUS] {
            assert_eq!(pin(&id, "n1", reached).await.unwrap(), Transport::Bus);
        }
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(row(&id).await, before);
        // The newest order still says where the node is.
        assert_eq!(
            pin(&order().await, "n1", None).await.unwrap(),
            Transport::Nats
        );
    }

    async fn begin_on_bus(id: &str) {
        pin(id, "n1", ON_BUS).await.unwrap();
        begin(id, "n1", "ping", Utc::now(), true).await.unwrap();
    }
}
