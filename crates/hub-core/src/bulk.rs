//! Gives each node the Hub's public key to pin ([`db::hub_key`]).

use orbit_proto::{action, bulk::HUB_KEY_PARAM};
use serde_json::{Value, json};

use crate::db;
use crate::operations::{JobError, db_err};

/// Adds the Hub's public key to the orders that configure a node, which pins it.
///
/// # Errors
/// The key cannot be read.
pub async fn configure_order(kind: &str, params: &mut Value) -> Result<(), JobError> {
    if matches!(kind, action::NODE_CONVERGE | action::ROLE_ADD) && params.is_object() {
        params[HUB_KEY_PARAM] = json!(db::hub_key::public_key().await.map_err(db_err)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::testing::testing)]
    async fn only_the_orders_that_configure_a_node_carry_the_hub_key(_app: laravel::Application) {
        let key = db::hub_key::public_key().await.unwrap();
        for kind in action::ALL {
            let mut params = json!({"roles": []});
            configure_order(kind, &mut params).await.unwrap();
            let expected = if matches!(*kind, action::NODE_CONVERGE | action::ROLE_ADD) {
                json!({"roles": [], "hub_public_key": key})
            } else {
                json!({"roles": []})
            };
            assert_eq!(params, expected, "{kind}");
        }
    }
}
