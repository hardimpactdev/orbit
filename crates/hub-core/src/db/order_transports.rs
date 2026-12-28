//! Over which transport each order goes ([`Transport`]), while the fleet moves from NATS to the message bus.
//!
//! An order keeps the transport it was first sent over: every retry, wait and cancellation goes there too, also after a
//! restart of the Hub, and never to the other one. A node keeps its results per order, but only what reaches it can be
//! recognized, so an order that waits on one transport and goes out on the other could run twice.

use uuid::Uuid;

use super::{Result, sql};
use crate::presence::Transport;

const NATS: &str = "nats";
const BUS: &str = "bus";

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
    let reached = reached.map(|transport| match transport {
        Transport::Nats => NATS,
        Transport::Bus => BUS,
    });
    // One statement decides, so of two calls at once the second finds what the first one saved.
    sql("INSERT INTO order_transports (order_id, node, transport) VALUES (?1, ?2, CASE
             WHEN ?3 IS NOT NULL AND NOT EXISTS (SELECT 1 FROM operations WHERE id = ?3 AND orders_pinned = 1)
             THEN 'nats'
             ELSE coalesce(?4,
                 (SELECT transport FROM order_transports WHERE node = ?2 ORDER BY rowid DESC LIMIT 1),
                 'nats')
             END)
         ON CONFLICT (order_id, node) DO NOTHING")?
    .bind(id)
    .bind(node)
    .bind(operation(id).map(|id| id.to_string()))
    .bind(reached)
    .statement()
    .await?;
    let missing = || laravel::Error::msg(format!("the transport of order {id} is not saved"));
    pinned(id, node).await?.ok_or_else(missing)
}

/// The transport that [`pin`] saved for the order `id` of `node`; none when it was never sent.
///
/// # Errors
/// The records cannot be read.
pub async fn pinned(id: &str, node: &str) -> Result<Option<Transport>> {
    let saved = sql("SELECT transport FROM order_transports WHERE order_id = ?1 AND node = ?2")?
        .bind(id)
        .bind(node)
        .scalar::<String>()
        .await?;
    // The table takes no other text.
    Ok(saved.map(|saved| match saved.as_str() {
        BUS => Transport::Bus,
        _ => Transport::Nats,
    }))
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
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
            "DELETE FROM migrations WHERE migration = '2026_12_28_990000_order_transports'",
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
    async fn a_renamed_node_keeps_its_orders_transports(_app: laravel::Application) {
        node("n1").await;
        let id = order().await;
        pin(&id, "n1", ON_BUS).await.unwrap();
        db::transaction(async |_| db::node_settings::rename("n1", "n3").await)
            .await
            .unwrap();
        assert_eq!(pin(&id, "n3", ON_NATS).await.unwrap(), Transport::Bus);
    }
}
