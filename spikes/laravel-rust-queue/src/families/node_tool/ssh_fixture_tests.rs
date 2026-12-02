use std::{fs, time::Duration};

use serde_json::{Value, json};
use tokio::time::Instant;

use super::{
    add, base_inventory,
    control_ssh::{Endpoint, HostKey, ReadError, SshIdentity, scan},
};

fn key(path: &str) -> (String, String) {
    let public = fs::read_to_string(format!("{path}.pub")).unwrap();
    let public = public
        .split_ascii_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ");
    let fingerprint = fs::read_to_string(format!("{path}.fingerprint")).unwrap();
    (public, fingerprint.trim().into())
}

#[test]
#[ignore = "requires the disposable nested-gateway SSH namespace"]
fn scoped_control_ssh() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let endpoint = Endpoint::new("127.0.0.1", 22517, "orbit").unwrap();
            let managed = Endpoint::new("127.0.0.1", 22, "orbit").unwrap();
            let identity_path = std::env::current_dir().unwrap().join("client");
            let identity = SshIdentity::configured(&identity_path).unwrap();
            let (public_key, fingerprint) = key("host");
            let (other, other_fingerprint) = key("other");
            let deadline = Instant::now() + Duration::from_secs(85);
            assert!(matches!(
                scan(&endpoint, &other_fingerprint, deadline).await,
                Err(ReadError::PinMismatch)
            ));
            assert!(matches!(
                scan(&endpoint, &fingerprint, Instant::now()).await,
                Err(ReadError::Deadline)
            ));
            let wrong_pin = HostKey::approved(&other, &other_fingerprint).unwrap();
            let pin = scan(&endpoint, &fingerprint, deadline).await.unwrap();
            let admission = base_inventory::Input {
                operation_id: 1,
                node_id: 17,
                profile: "services",
                expected: &json!({}),
                websocket_port: 0,
                backing_containers: &[],
            };
            let request: Value =
                serde_json::from_slice(&fs::read("request.json").unwrap()).unwrap();
            let verifier = request["verifier"].as_str().unwrap();
            assert_eq!(
                base_inventory::collect(
                    &identity, &endpoint, &wrong_pin, &admission, verifier, deadline
                )
                .await,
                Err(ReadError::Transport)
            );
            assert_eq!(
                base_inventory::collect(
                    &identity,
                    &endpoint,
                    &pin,
                    &admission,
                    verifier,
                    Instant::now()
                )
                .await,
                Err(ReadError::Deadline)
            );
            let report =
                base_inventory::collect(&identity, &endpoint, &pin, &admission, verifier, deadline)
                    .await
                    .unwrap();
            assert_eq!(
                report["agent_secret_match"],
                json!({"status":"ok","match":true})
            );
            assert_eq!(
                report["files"]["/etc/orbit/agent/secret"],
                json!({
                    "status":"ok","owner":"root","group":"root","mode":"0600","type":"regular",
                })
            );
            fs::write("rust-answer.json", serde_json::to_vec(&report).unwrap()).unwrap();

            let observation = add::observe_existing_mac(
                &identity,
                &endpoint,
                &managed,
                "127.0.0.1".parse().unwrap(),
                &fingerprint,
                Some("arm64"),
                deadline,
            )
            .await
            .unwrap();
            assert_eq!(observation.architecture, "arm64");
            assert_eq!(observation.fingerprint, fingerprint);
            assert_eq!(observation.public_key, public_key);
        });
}

#[test]
fn rejects_ssh_argument_syntax_in_endpoints() {
    for host in [
        "-V",
        "host,other",
        "host\nother",
        "file:///target",
        "user@target",
        "127.0.0.1%lo",
    ] {
        assert!(Endpoint::new(host, 22, "orbit").is_err());
    }
    assert!(Endpoint::new("host", 22, "user@other").is_err());
    assert!(Endpoint::new("host", 0, "orbit").is_err());
    assert!(Endpoint::new("peer.example", 22, "orbit").is_ok());
    assert!(Endpoint::new("::1", 22, "orbit").is_ok());
}
