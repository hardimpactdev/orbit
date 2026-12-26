//! Node fixtures for operations that a fake agent carries out.
use chrono::Utc;
use orbit_hub_core::{
    bus::fake::Agent,
    db::{self, SealKeyRecord},
    presence,
};

/// Records the online node `name` with `roles` active and `agent`'s seal key, so `agent` can open its orders and calls.
pub async fn online_node(agent: &Agent, name: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, "10.0.0.5", &[], now)
        .await
        .expect("valid Hub test fixture");
    for role in roles {
        db::set_role(name, role, "active", now)
            .await
            .expect("valid Hub test fixture");
    }
    let key = db::record_seal_key(name, &agent.seal_key(name))
        .await
        .expect("valid Hub test fixture");
    // The first key stays: an earlier heartbeat would leave the agent unable to open an order.
    assert_eq!(key, SealKeyRecord::Recorded, "node {name} had no seal key");
    assert!(
        presence::test_seen(name, "0.1.0", now)
            .await
            .expect("valid Hub test fixture"),
        "node {name} is recorded"
    );
}
