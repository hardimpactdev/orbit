use std::{io::Write, path::PathBuf};

use orbit_gateway::swamp_vault::VaultTransport;

#[tokio::test]
#[ignore = "requires a disposable Swamp TLS endpoint, two run-token generations and orbit-control-inputs"]
async fn copies_to_swamp_after_live_credential_rotation() {
    let path = |name| PathBuf::from(std::env::var_os(name).expect("fixture path missing"));
    let root = tempfile::tempdir().expect("private temporary directory");
    let environment = root.path().join("gateway.env");
    let initial = path("SWAMP_VAULT_FIRST_TOKEN_FILE");
    let renewed = path("SWAMP_VAULT_SECOND_TOKEN_FILE");
    let publish = |source| {
        let token = std::fs::read_to_string(source).expect("fixture token unreadable");
        let mut next = tempfile::NamedTempFile::new_in(root.path()).expect("fixture env");
        writeln!(next, "ORBIT_SWAMP_RUN_TOKEN={}", token.trim()).expect("write fixture env");
        next.persist(&environment).expect("publish fixture env");
    };
    let transport = VaultTransport::new(
        std::env::var("ORBIT_SWAMP_ADDRESS").expect("fixture address"),
        path("ORBIT_SWAMP_CA_PATH"),
        environment.clone(),
    );
    let key = format!("analytics-plausible-{}", uuid::Uuid::new_v4());
    publish(&initial);
    transport
        .put("orbit-control-inputs", &key, "fixture-first")
        .await
        .expect("first copy");
    // A transport that keeps the initial in-memory token would incorrectly accept this copy.
    let rejected = root.path().join("rejected.token");
    std::fs::write(&rejected, "invalid-fixture-generation").expect("fixture token");
    publish(&rejected);
    assert!(
        transport
            .put("orbit-control-inputs", &key, "fixture-refused")
            .await
            .is_err()
    );
    publish(&renewed);
    transport
        .put("orbit-control-inputs", &key, "fixture-second")
        .await
        .expect("renewed copy");
}
