//! The orders the Hub gives its nodes on the message bus, signed ([`orbit_bus_proto::order`]). The saved Operation is the
//! Hub's only record of an order: a job that goes on after a restart sends the same order id again, and the node's journal
//! answers what already ran.

use chrono::{DateTime, Utc};
use orbit_bus_proto::order::Order;
use serde_json::Value;
use zeroize::Zeroizing;

use crate::db;
use crate::operations::{JobError, db_err};

/// The order `order_id` for `node`, signed. Its parameters are in it in the clear, so it goes nowhere but into a call on the
/// bus, and into no log or error.
///
/// # Errors
/// `order.invalid` for an id no node takes, `order.too_large`, or the signing key cannot be read.
pub async fn sign(
    order_id: &str,
    kind: &str,
    node: &str,
    params: &Value,
    expires_at: DateTime<Utc>,
) -> Result<Zeroizing<Vec<u8>>, JobError> {
    if !orbit_proto::is_order_id(order_id) {
        return Err(JobError::coded(
            "order.invalid",
            "the order's id is malformed",
        ));
    }
    let params = serde_json::to_vec(params)
        .map_err(|_| JobError::coded("order.invalid", "the parameters are no JSON"))?;
    let key = db::hub_key::signing_key().await.map_err(db_err)?;
    let order = Order {
        order_id: order_id.to_owned(),
        kind: kind.to_owned(),
        node: node.to_owned(),
        expires_at: expires_at.timestamp(),
        params,
    };
    order.sign(&key).map(Zeroizing::new).map_err(|_| {
        JobError::coded(
            "order.too_large",
            format!("the {kind} order does not fit one message of the bus"),
        )
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use orbit_bus_proto::MAX_PAYLOAD;
    use serde_json::json;

    use super::*;

    /// A node checks an order with the very key it pins at its enrollment.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_reads_what_the_hub_signed_with_the_key_it_pins(_app: laravel::Application) {
        let (now, params) = (Utc::now(), json!({"password": "hunter2"}));
        let expires_at = now + TimeDelta::hours(2);
        let signed = sign("op.ping.0", "ping", "studio", &params, expires_at);
        let signed = signed.await.unwrap();
        let pinned = db::hub_key::public_key().await.unwrap();
        let pinned = orbit_proto::bulk::parse_hub_key(&pinned).unwrap();
        let order = Order::verify(&signed, &pinned, "studio", now.timestamp()).unwrap();
        assert_eq!((&*order.order_id, &*order.kind), ("op.ping.0", "ping"));
        assert_eq!(order.expires_at, expires_at.timestamp());
        let read: Value = serde_json::from_slice(&order.params).unwrap();
        assert_eq!(read, params);
        assert!(Order::verify(&signed, &pinned, "beast", now.timestamp()).is_err());

        let bad = sign("../x", "ping", "studio", &params, expires_at).await;
        assert_eq!(bad.unwrap_err().code(), "order.invalid");
        let large = json!({"password": "hunter2".repeat(MAX_PAYLOAD / 7)});
        let error = sign("op.ping.1", "ping", "studio", &large, expires_at).await;
        let error = error.unwrap_err();
        assert_eq!(error.code(), "order.too_large");
        assert!(!error.message().contains("hunter2"));
    }
}
