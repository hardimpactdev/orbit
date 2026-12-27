//! The orders the Hub gives its nodes on the message bus, signed ([`orbit_bus_proto::order`]). The saved Operation is the
//! Hub's only record of an order: a job that goes on after a restart sends the same order id again, and the node's journal
//! answers what already ran.

use orbit_bus_proto::order;
use orbit_proto::Order;
use zeroize::Zeroizing;

use crate::db;
use crate::operations::{JobError, db_err};

/// `order` for `node`, signed. Its parameters are in it in the clear, so it goes nowhere but into a call on the bus, and
/// into no log or error.
///
/// # Errors
/// `order.invalid` for an id no node takes, `order.too_large`, or the signing key cannot be read.
pub async fn sign(node: &str, order: &Order) -> Result<Zeroizing<Vec<u8>>, JobError> {
    if !orbit_proto::is_order_id(&order.id) {
        return Err(JobError::coded(
            "order.invalid",
            "the order's id is malformed",
        ));
    }
    let params = serde_json::to_vec(&order.params)
        .map_err(|_| JobError::coded("order.invalid", "the parameters are no JSON"))?;
    let key = db::hub_key::signing_key().await.map_err(db_err)?;
    let mut signed = order::Order {
        order_id: order.id.clone(),
        kind: order.kind.clone(),
        node: node.to_owned(),
        expires_at: order.expires_at.timestamp(),
        params,
    };
    let bytes = signed.sign(&key).map(Zeroizing::new);
    zeroize::Zeroize::zeroize(&mut signed.params);
    bytes.map_err(|_| {
        JobError::coded(
            "order.too_large",
            format!(
                "the {} order does not fit one message of the bus",
                order.kind
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use chrono::{TimeDelta, Utc};
    use orbit_bus_proto::MAX_PAYLOAD;
    use serde_json::{Value, json};

    use super::*;

    /// A node checks an order with the very key it pins at its enrollment.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_reads_what_the_hub_signed_with_the_key_it_pins(_app: laravel::Application) {
        let (now, params) = (Utc::now(), json!({"password": "hunter2"}));
        let expires_at = now + TimeDelta::hours(2);
        let order = |id: &str, params: &Value| Order {
            id: id.into(),
            kind: "ping".into(),
            params: params.clone(),
            expires_at,
        };
        let signed = sign("studio", &order("op.ping.0", &params)).await.unwrap();
        let pinned = db::hub_key::public_key().await.unwrap();
        let pinned = orbit_proto::bulk::parse_hub_key(&pinned).unwrap();
        let read = order::Order::verify(&signed, &pinned, "studio", now.timestamp()).unwrap();
        assert_eq!((&*read.order_id, &*read.kind), ("op.ping.0", "ping"));
        assert_eq!(read.expires_at, expires_at.timestamp());
        let read: Value = serde_json::from_slice(&read.params).unwrap();
        assert_eq!(read, params);
        assert!(order::Order::verify(&signed, &pinned, "beast", now.timestamp()).is_err());

        let bad = sign("studio", &order("../x", &params)).await;
        assert_eq!(bad.unwrap_err().code(), "order.invalid");
        let large = json!({"password": "hunter2".repeat(MAX_PAYLOAD / 7)});
        let error = sign("studio", &order("op.ping.1", &large)).await;
        let error = error.unwrap_err();
        assert_eq!(error.code(), "order.too_large");
        assert!(!error.message().contains("hunter2"));
    }
}
