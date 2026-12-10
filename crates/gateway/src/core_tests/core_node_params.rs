use orbit_gateway_nodes::operations::node::{node_setup_params, role_remove_params};
use serde_json::json;
#[laravel::test(app = crate::app::testing)]
async fn node_setup_sends_login_access_and_the_stored_fleet_root(_app: laravel::Application) {
    let before = node_setup_params("nckrtl", "ssh-ed25519 AAAA", false)
        .await
        .unwrap();
    assert_eq!(
        before,
        json!({"login_user": "nckrtl", "public_key": "ssh-ed25519 AAAA", "harden_ssh": false})
    );
    let root = crate::pki::generate(false).await.unwrap();
    let after = node_setup_params("nckrtl", "ssh-ed25519 AAAA", false)
        .await
        .unwrap();
    assert_eq!(
        after,
        json!({
            "login_user": "nckrtl",
            "public_key": "ssh-ed25519 AAAA",
            "harden_ssh": false,
            "fleet_root_ca": root.certificate,
        })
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
