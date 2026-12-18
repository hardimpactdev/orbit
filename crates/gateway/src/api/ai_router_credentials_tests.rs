//! Hub-issued per-Instance AI Router credentials on the Gateway's own database and extension host:
//! - each Instance (`default` and its siblings) gets its own random credential, never derived from a node seed, and a
//!   repeated fetch returns the same one, also after the node's NATS key changes;
//! - a revocation is durable: repeated fetches and checks see it, and only an explicit reissue restores access, with a
//!   new credential; siblings and `default` keep working;
//! - an Instance destroy revokes its credential through the extension's teardown;
//! - a restricted task Instance or an Instance with a task guard is tagged guarded; an unrestricted development or
//!   feature Instance without a guard is untagged and keeps every model;
//! - production Instances and other nodes' Instances get no credential.

use chrono::Utc;
use laravel::Application;
use orbit_ai_forwarder::{CredentialDecision, InstanceCredential};
use orbit_ext_ai_router::InstanceCredentials;
use orbit_extension::Host;

use crate::db;

const NODE: &str = "credential-node";
const OTHER: &str = "credential-other";

async fn exec(statement: &'static str, id: i64) {
    db::sql(statement)
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
}

/// A sibling of `source` in its Project, on its node.
async fn sibling(source: i64, name: &str) -> i64 {
    db::sql(
        "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
         SELECT project_id, node, ?2, 'active', created_at, updated_at FROM instances WHERE id = ?1",
    )
    .unwrap()
    .bind(source)
    .bind(name.to_owned())
    .statement()
    .await
    .unwrap();
    db::sql("SELECT max(id) FROM instances")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

async fn fleet() -> (i64, i64, i64) {
    let now = Utc::now();
    for (node, role) in [(NODE, "app-dev"), (OTHER, "app-dev")] {
        db::insert_node(node, "10.44.0.42", &[role.into()], now)
            .await
            .unwrap();
        db::set_role(node, role, "active", now).await.unwrap();
    }
    let default =
        orbit_gateway_test_support::instance_on(NODE, "credentials", "laravel-app", "active").await;
    (
        default,
        sibling(default, "feature-a").await,
        sibling(default, "feature-b").await,
    )
}

async fn issued(host: &dyn Host, id: i64) -> (InstanceCredential, bool) {
    match InstanceCredentials::fetch(host, NODE, id).await.unwrap() {
        CredentialDecision::Issued {
            instance_id,
            credential,
            guarded,
        } => {
            assert_eq!(instance_id, id);
            (credential, guarded)
        }
        other => panic!("Instance {id}: {other:?}"),
    }
}

async fn verified(host: &dyn Host, credential: &InstanceCredential) -> CredentialDecision {
    InstanceCredentials::verify(host, NODE, credential)
        .await
        .unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn ai_router_credentials_are_random_per_instance_and_revocation_is_durable(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let (default, first, second) = fleet().await;

    let (default_key, _) = issued(&*host, default).await;
    let (first_key, _) = issued(&*host, first).await;
    let (second_key, _) = issued(&*host, second).await;
    // Every Instance has its own credential; a clone never holds its source's.
    assert_ne!(default_key, first_key);
    assert_ne!(first_key, second_key);
    assert_ne!(default_key, second_key);
    for (id, key) in [
        (default, &default_key),
        (first, &first_key),
        (second, &second_key),
    ] {
        let container = format!("instance-{id}");
        assert!(orbit_ai_forwarder::is_placeholder_for(
            key.expose().as_bytes(),
            &container
        ));
        // Not the seed HMAC placeholder the node would derive.
        assert_ne!(
            key.expose(),
            orbit_ai_forwarder::placeholder("node-seed", &container)
        );
    }
    // A repeated fetch, as a wake or reconciliation does, returns the recorded credential, also after the node's NATS
    // key changes: the credential has nothing to do with the seed.
    db::set_nats_key(NODE, &nkeys::KeyPair::new_user().public_key())
        .await
        .unwrap();
    assert_eq!(issued(&*host, first).await.0, first_key);
    // Only the material is stored encrypted, and no column holds the plaintext.
    let stored = db::sql("SELECT credential, credential_sha256 FROM ai_router_instance_credentials WHERE instance_id = ?1")
        .unwrap()
        .bind(first)
        .select_one()
        .await
        .unwrap()
        .unwrap();
    for column in 0..2 {
        let raw: String = stored.try_get(column).unwrap();
        assert!(!raw.contains(first_key.expose()));
    }

    assert_eq!(
        verified(&*host, &first_key).await,
        CredentialDecision::Verified {
            instance_id: first,
            guarded: false
        }
    );
    // A credential presented on another node, or a forged one, does not verify.
    assert_eq!(
        InstanceCredentials::verify(&*host, OTHER, &first_key)
            .await
            .unwrap(),
        CredentialDecision::InstanceDenied
    );
    let forged = InstanceCredential::new(format!("instance-{first}.{}", "A".repeat(43)));
    assert_eq!(verified(&*host, &forged).await, CredentialDecision::Unknown);
    assert_eq!(
        InstanceCredentials::fetch(&*host, OTHER, first)
            .await
            .unwrap(),
        CredentialDecision::InstanceDenied
    );

    InstanceCredentials::revoke(&*host, first).await.unwrap();
    for _ in 0..3 {
        assert_eq!(
            InstanceCredentials::fetch(&*host, NODE, first)
                .await
                .unwrap(),
            CredentialDecision::Revoked
        );
        assert_eq!(
            verified(&*host, &first_key).await,
            CredentialDecision::Revoked
        );
    }
    // A second revocation keeps the first revocation time.
    let revoked_at = async || {
        db::sql("SELECT revoked_at FROM ai_router_instance_credentials WHERE instance_id = ?1")
            .unwrap()
            .bind(first)
            .scalar::<String>()
            .await
            .unwrap()
    };
    let at = revoked_at().await;
    InstanceCredentials::revoke(&*host, first).await.unwrap();
    assert_eq!(revoked_at().await, at);
    // The siblings and default keep working.
    assert_eq!(issued(&*host, default).await.0, default_key);
    assert_eq!(issued(&*host, second).await.0, second_key);
    assert!(matches!(
        verified(&*host, &second_key).await,
        CredentialDecision::Verified { instance_id, .. } if instance_id == second
    ));

    // Only an explicit reissue restores access, with a new credential; the revoked one stays refused.
    InstanceCredentials::reissue(&*host, first).await.unwrap();
    let (reissued, _) = issued(&*host, first).await;
    assert_ne!(reissued, first_key);
    assert_eq!(
        verified(&*host, &first_key).await,
        CredentialDecision::Unknown
    );
    assert!(matches!(
        verified(&*host, &reissued).await,
        CredentialDecision::Verified { instance_id, .. } if instance_id == first
    ));

    // A revocation recorded before any issue holds too.
    let third = sibling(default, "feature-c").await;
    InstanceCredentials::revoke(&*host, third).await.unwrap();
    assert_eq!(
        InstanceCredentials::fetch(&*host, NODE, third)
            .await
            .unwrap(),
        CredentialDecision::Revoked
    );
}

#[laravel::test(app = crate::app::testing)]
async fn ai_router_credentials_are_revoked_on_instance_teardown(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let (default, first, _) = fleet().await;
    let (default_key, _) = issued(&*host, default).await;
    let (first_key, _) = issued(&*host, first).await;
    for extension in crate::extensions::registry().iter() {
        extension.teardown_instance(first).await.unwrap();
    }
    assert_eq!(
        verified(&*host, &first_key).await,
        CredentialDecision::Revoked
    );
    assert_eq!(
        InstanceCredentials::fetch(&*host, NODE, first)
            .await
            .unwrap(),
        CredentialDecision::Revoked
    );
    assert_eq!(issued(&*host, default).await.0, default_key);
    // A destroyed Instance's credential is denied with the Instance.
    exec("DELETE FROM instances WHERE id = ?1", first).await;
    assert_eq!(
        verified(&*host, &first_key).await,
        CredentialDecision::InstanceDenied
    );
}

#[laravel::test(app = crate::app::testing)]
async fn ai_router_credentials_tag_guarded_containers_and_allow_unguarded_ones(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let (default, task, guarded) = fleet().await;
    exec(
        "INSERT INTO instance_restricted_guests (instance_id) VALUES (?1)",
        task,
    )
    .await;
    exec(
        "INSERT INTO ai_router_guarded_instances (instance_id) VALUES (?1)",
        guarded,
    )
    .await;

    // An unrestricted development or feature Instance without a guard is untagged: every model stays open to it.
    let (default_key, untagged) = issued(&*host, default).await;
    assert!(!untagged);
    assert!(!InstanceCredentials::guarded(&*host, default).await.unwrap());
    assert_eq!(
        verified(&*host, &default_key).await,
        CredentialDecision::Verified {
            instance_id: default,
            guarded: false
        }
    );
    // A restricted task Instance and an Instance with a written guard are tagged by the Hub.
    for id in [task, guarded] {
        let (key, tagged) = issued(&*host, id).await;
        assert!(tagged, "Instance {id}");
        assert!(InstanceCredentials::guarded(&*host, id).await.unwrap());
        assert_eq!(
            verified(&*host, &key).await,
            CredentialDecision::Verified {
                instance_id: id,
                guarded: true
            }
        );
    }

    // A production Instance never gets a credential.
    exec(
        "UPDATE instances SET kind = 'production' WHERE id = ?1",
        default,
    )
    .await;
    assert_eq!(
        InstanceCredentials::fetch(&*host, NODE, default)
            .await
            .unwrap(),
        CredentialDecision::InstanceDenied
    );
    assert_eq!(
        verified(&*host, &default_key).await,
        CredentialDecision::InstanceDenied
    );
    assert_eq!(
        InstanceCredentials::reissue(&*host, default)
            .await
            .unwrap_err()
            .code,
        "ai_router.instance_unavailable"
    );
}
