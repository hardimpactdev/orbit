use orbit_gateway_nodes::operations::node::{node_setup_params, role_remove_params};
use serde_json::json;
#[test]
fn node_setup_names_the_login_user_and_the_gateways_key() {
    assert_eq!(
        node_setup_params("nckrtl", "ssh-ed25519 AAAA", false),
        json!({"login_user": "nckrtl", "public_key": "ssh-ed25519 AAAA", "harden_ssh": false})
    );
}

#[test]
fn role_remove_sends_purge_to_the_agent() {
    assert_eq!(
        role_remove_params("database", true),
        json!({"role": "database", "purge": true})
    );
    assert_eq!(
        role_remove_params("database", false),
        json!({"role": "database", "purge": false})
    );
}
