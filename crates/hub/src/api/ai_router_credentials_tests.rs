//! Hub-issued per-Instance AI Router credentials, asked for as a Linux node does: over the extension's private NATS
//! credential responder, with the Hub's own database and extension host behind it.
//! - each Instance (`default` and its siblings) gets its own random credential, never derived from a node seed, and a
//!   repeated fetch returns the same one, also after the node's NATS key changes;
//! - a revocation is durable: repeated fetches and checks see it; siblings and `default` keep working;
//! - an Instance destroy revokes its credential through the extension's teardown;
//! - no Instance is tagged as guarded, not even a restricted task Instance or one an earlier Hub guarded, and an agent of
//!   the previous release hears so in every message;
//! - production Instances and other nodes' Instances get no credential.
//!
//! The offline tests call the authenticated request handler with the Hub host. The live tests need a
//! `nats-server`: run them with `ORBIT_TEST_NATS_SERVER` set and `--ignored`.

use std::time::Duration;

use chrono::Utc;
use futures::StreamExt as _;
use laravel::{Application, crypt::Encrypted, model::FillValue};
use nkeys::KeyPair;
use orbit_ai_forwarder::{
    CredentialClient, CredentialDecision, CredentialRequest, InstanceCredential,
};
use orbit_extension::Host;
use orbit_hub_core::{node_requests::NodeRequests, testing::CredentialFixture};

use crate::{db, nats_auth::tests::Live};

const NODE: &str = "credential-node";
const OTHER: &str = "credential-other";
/// The subject prefix the test auth callout expects.
const PREFIX: &str = "alt";

/// A live NATS server with the Hub's auth callout, and a Hub that answers on it.
async fn hub() -> (Live, Application, [KeyPair; 2]) {
    let keys = [KeyPair::new_user(), KeyPair::new_user()];
    let live = Live::start(&[(NODE, &keys[0]), (OTHER, &keys[1])]).await;
    let nats = live.hub.clone();
    let app = crate::app::testing_builder(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = PREFIX.into();
    })
    .create();
    (live, app, keys)
}

/// The node's credential client on its own NATS connection.
async fn client(live: &Live, node: &str, key: &KeyPair) -> CredentialClient {
    let connection = async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
        .custom_inbox_prefix(orbit_proto::subject::inbox(node))
        .connect(&live.url)
        .await
        .unwrap();
    CredentialClient::new(connection, PREFIX, node)
}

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

async fn enable_models() {
    let saved = FillValue::<Encrypted<String>>::fill("fixture-cliproxy-client".to_owned())
        .await
        .unwrap();
    db::sql(
        "INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
         VALUES (1, 'http://127.0.0.1:9/proxy', ?1, ?1, '', '')",
    )
    .unwrap()
    .bind(saved)
    .statement()
    .await
    .unwrap();
    crate::api::extensions::enable("ai-router").await.unwrap();
}

/// Two Linux app-dev nodes and three Instances on `NODE`, independent of model activation.
async fn fleet(live: &Live, keys: &[KeyPair; 2]) -> ([CredentialClient; 2], (i64, i64, i64)) {
    let now = Utc::now();
    for (node, key) in [(NODE, &keys[0]), (OTHER, &keys[1])] {
        db::insert_node(node, "10.44.0.42", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role(node, "app-dev", "active", now).await.unwrap();
        db::set_nats_key(node, &key.public_key()).await.unwrap();
    }
    let default =
        orbit_hub_test_support::instance_on(NODE, "credentials", "laravel-app", "active").await;
    let instances = (
        default,
        sibling(default, "feature-a").await,
        sibling(default, "feature-b").await,
    );
    let clients = [
        client(live, NODE, &keys[0]).await,
        client(live, OTHER, &keys[1]).await,
    ];
    (clients, instances)
}

async fn issued(node: &CredentialClient, id: i64) -> (InstanceCredential, bool) {
    match node.fetch(id).await {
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

/// Destroys the Instance's extension state as an Instance destroy does, through the registry.
async fn teardown(id: i64) {
    for extension in crate::extensions::registry().iter() {
        extension.teardown_instance(id).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_proxy_merge_disabled_models_keep_linux_credentials() {
    let (live, app, keys) = hub().await;
    app.scope(async || {
        let ([node, _], (id, _, _)) = fleet(&live, &keys).await;
        // A fresh Hub must serve Linux credentials before any model setup.
        crate::extensions::reconcile_runtime("ai-router").await;
        // The node requests on a separate connection. A socket flush can finish
        // before NATS processes the Hub's SUB, so wait for a reply on that connection.
        live.hub
            .request("$JS.API.INFO", Default::default())
            .await
            .expect("NATS processed the Hub's credential subscription");
        let (key, _) = issued(&node, id).await;
        enable_models().await;
        assert_eq!(issued(&node, id).await.0, key);
        crate::api::extensions::disable("ai-router").await.unwrap();
        assert_eq!(issued(&node, id).await.0, key);
        assert!(matches!(node.check(&key).await, CredentialDecision::Verified {instance_id, ..} if instance_id == id));
    }).await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_ai_router_credentials_are_random_per_instance_and_revocation_is_durable() {
    let (live, app, keys) = hub().await;
    app.scope(async || {
        let ([node, other], (default, first, second)) = fleet(&live, &keys).await;
        enable_models().await;

        let (default_key, _) = issued(&node, default).await;
        let (first_key, _) = issued(&node, first).await;
        let (second_key, _) = issued(&node, second).await;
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
        // A repeated fetch, as a wake or reconciliation does, returns the recorded credential, also after the node's
        // NATS key changes: the credential has nothing to do with the seed.
        db::set_nats_key(NODE, &KeyPair::new_user().public_key())
            .await
            .unwrap();
        assert_eq!(issued(&node, first).await.0, first_key);
        // Only the material is stored encrypted, and no column holds the plaintext.
        let stored = db::sql(
            "SELECT credential, credential_sha256 FROM ai_router_instance_credentials WHERE instance_id = ?1",
        )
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
            node.check(&first_key).await,
            CredentialDecision::Verified {
                instance_id: first,
                guarded: false
            }
        );
        // A credential presented on another node, or a forged one, does not verify.
        assert_eq!(
            other.check(&first_key).await,
            CredentialDecision::InstanceDenied
        );
        let forged = InstanceCredential::new(format!("instance-{first}.{}", "A".repeat(43)));
        assert_eq!(node.check(&forged).await, CredentialDecision::Unknown);
        assert_eq!(other.fetch(first).await, CredentialDecision::InstanceDenied);

        teardown(first).await;
        for _ in 0..3 {
            assert_eq!(node.fetch(first).await, CredentialDecision::Revoked);
            assert_eq!(node.check(&first_key).await, CredentialDecision::Revoked);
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
        teardown(first).await;
        assert_eq!(revoked_at().await, at);
        // The siblings and default keep working.
        assert_eq!(issued(&node, default).await.0, default_key);
        assert_eq!(issued(&node, second).await.0, second_key);
        assert!(matches!(
            node.check(&second_key).await,
            CredentialDecision::Verified { instance_id, .. } if instance_id == second
        ));

        // A revocation recorded before any issue holds too.
        let third = sibling(default, "feature-c").await;
        teardown(third).await;
        assert_eq!(node.fetch(third).await, CredentialDecision::Revoked);

        // A destroyed Instance's credential is denied with the Instance.
        exec("DELETE FROM instances WHERE id = ?1", first).await;
        assert_eq!(
            node.check(&first_key).await,
            CredentialDecision::InstanceDenied
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_ai_router_credentials_are_never_guarded_and_never_for_production() {
    let (live, app, keys) = hub().await;
    app.scope(async || {
        let ([node, _], (default, task, guarded)) = fleet(&live, &keys).await;
        enable_models().await;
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
        for id in [default, task, guarded] {
            let (key, tagged) = issued(&node, id).await;
            assert!(!tagged, "Instance {id}");
            // As an earlier Hub recorded it.
            exec(
                "UPDATE ai_router_instance_credentials SET guarded = 1 WHERE instance_id = ?1",
                id,
            )
            .await;
            assert_eq!(issued(&node, id).await, (key.clone(), false));
            assert_eq!(
                node.check(&key).await,
                CredentialDecision::Verified {
                    instance_id: id,
                    guarded: false
                }
            );
        }

        // A production Instance never gets a credential.
        let (default_key, _) = issued(&node, default).await;
        exec(
            "UPDATE instances SET kind = 'production' WHERE id = ?1",
            default,
        )
        .await;
        assert_eq!(
            node.fetch(default).await,
            CredentialDecision::InstanceDenied
        );
        assert_eq!(
            node.check(&default_key).await,
            CredentialDecision::InstanceDenied
        );
    })
    .await;
}

/// What a Hub at `437e9493` holds `guarded` against before each task turn (its `InstanceCredentials::ready`): it refuses
/// the turn with `ai_router.credential_mismatch` when they differ, and never retries.
async fn as_the_previous_hub_checks(id: i64) -> (bool, bool) {
    let row = db::sql(
        "SELECT guarded,
                EXISTS (SELECT 1 FROM instance_restricted_guests WHERE instance_id = ?1)
                OR EXISTS (SELECT 1 FROM ai_router_guarded_instances WHERE instance_id = ?1)
         FROM ai_router_instance_credentials WHERE instance_id = ?1",
    )
    .unwrap()
    .bind(id)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    (row.try_get(0).unwrap(), row.try_get(1).unwrap())
}

/// A rollback stops this Hub first. It then answers no node any more, and the previous Hub finds each record as it
/// expects it, so a task this Hub started goes on without a repair or another credential.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_stopping_hub_hands_its_credentials_back_to_the_previous_release() {
    let (live, app, keys) = hub().await;
    app.scope(async || {
        let ([node, _], (default, task, marked)) = fleet(&live, &keys).await;
        enable_models().await;
        db::instances::restrict_guest(task).await.unwrap();
        exec(
            "INSERT INTO ai_router_guarded_instances (instance_id) VALUES (?1)",
            marked,
        )
        .await;
        let held = [
            issued(&node, default).await,
            issued(&node, task).await,
            issued(&node, marked).await,
        ];
        // An unrestricted Instance an earlier Hub tagged for a guard that is gone.
        exec(
            "UPDATE ai_router_instance_credentials SET guarded = 1 WHERE instance_id = ?1",
            default,
        )
        .await;
        assert_eq!(as_the_previous_hub_checks(default).await, (true, false));
        for id in [task, marked] {
            assert_eq!(as_the_previous_hub_checks(id).await, (false, true));
        }

        let fixture = app.resolve::<CredentialFixture>().await;
        let host = app.resolve::<dyn Host>().await;
        // The process under test answers on a prefix of its own, beside the application's responder.
        let subject = orbit_ai_forwarder::credential_subject("stopping", "*");
        let requests = NodeRequests::subscribe(&live.hub, subject).await.unwrap();
        live.hub.flush().await.unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let stopped = Box::pin(async move { drop(stopped.await) });
        let inbox = format!("{}.fetch", orbit_proto::subject::inbox(NODE));
        let mut answers = live.hub.subscribe(inbox.clone()).await.unwrap();
        let mut ask = async || {
            let subject = orbit_ai_forwarder::credential_subject("stopping", NODE);
            let request = serde_json::to_vec(&CredentialRequest::Fetch { instance_id: task });
            let request = request.unwrap().into();
            let sent = live
                .hub
                .publish_with_reply(subject, inbox.clone(), request)
                .await;
            sent.unwrap();
            tokio::time::timeout(Duration::from_secs(1), answers.next())
                .await
                .ok()?
        };
        let ((), ()) = tokio::join!((fixture.serve)(&*host, requests, stopped), async {
            let answer = ask().await.unwrap();
            assert_eq!(
                serde_json::from_slice::<CredentialDecision>(&answer.payload).unwrap(),
                CredentialDecision::Issued {
                    instance_id: task,
                    credential: held[1].0.clone(),
                    guarded: false,
                }
            );
            assert_eq!(as_the_previous_hub_checks(task).await, (false, true));
            stop.send(()).unwrap();
        });
        let nobody = ask().await.unwrap().status;
        assert_eq!(nobody, Some(async_nats::StatusCode::NO_RESPONDERS));
        assert_eq!(as_the_previous_hub_checks(default).await, (false, false));
        for id in [task, marked] {
            assert_eq!(as_the_previous_hub_checks(id).await, (true, true));
        }
        // The same credentials, and still no guard for an agent, should this Hub come back.
        for (id, held) in [default, task, marked].into_iter().zip(held) {
            assert_eq!(issued(&node, id).await, held);
            assert!(!held.1);
        }
    })
    .await;
}

async fn mac_instance(node: &str) -> i64 {
    db::insert_node(node, "10.44.0.20", &[], Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform(node, "macos")
        .await
        .unwrap();
    let id = orbit_hub_test_support::instance_on(node, node, "laravel-app", "active").await;
    db::instances::restrict_guest(id).await.unwrap();
    id
}

async fn ask(host: &dyn Host, node: &str, request: CredentialRequest) -> CredentialDecision {
    let fixture = laravel::resolve::<CredentialFixture>().await.unwrap();
    (fixture.answer)(host, node, &serde_json::to_vec(&request).unwrap()).await
}

#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_fetch_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    let fetch =
        async |node: &str| ask(&*host, node, CredentialRequest::Fetch { instance_id: id }).await;
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 0);
    assert_eq!(fetch(NODE).await, CredentialDecision::InstanceDenied);
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 1);
    let first = fetch(NODE).await;
    assert_eq!(fetch(NODE).await, first);

    let other = mac_instance("another-mac").await;
    db::instances::set_vm_template(other, "mac-base")
        .await
        .unwrap();
    assert_eq!(
        fetch("another-mac").await,
        CredentialDecision::InstanceDenied
    );
    let CredentialDecision::Issued {
        credential,
        instance_id,
        guarded: false,
    } = first
    else {
        panic!("expected a VM credential")
    };
    assert_eq!(instance_id, id);
    assert_eq!(credential.instance_id(), Some(id));
    let verify = async |node: &str| {
        ask(
            &*host,
            node,
            CredentialRequest::Verify {
                credential: credential.clone(),
            },
        )
        .await
    };
    assert_eq!(
        verify("another-mac").await,
        CredentialDecision::InstanceDenied
    );
    let sibling_id = sibling(id, "task-two").await;
    db::instances::set_vm_template(sibling_id, "mac-base")
        .await
        .unwrap();
    exec("UPDATE instances SET kind = 'production' WHERE id = ?1", id).await;
    assert_eq!(verify(NODE).await, CredentialDecision::InstanceDenied);
    assert_eq!(fetch(NODE).await, CredentialDecision::InstanceDenied);
}

#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_verify_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    let fetch = async || {
        let CredentialDecision::Issued { credential, .. } =
            ask(&*host, NODE, CredentialRequest::Fetch { instance_id: id }).await
        else {
            panic!("expected a VM credential")
        };
        credential
    };
    let verify = async |credential: &InstanceCredential| {
        ask(
            &*host,
            NODE,
            CredentialRequest::Verify {
                credential: credential.clone(),
            },
        )
        .await
    };
    let placeholder = InstanceCredential::new(orbit_ai_forwarder::placeholder(
        "seed",
        &format!("instance-{id}"),
    ));
    let unissued = CredentialDecision::Unissued {
        instance_id: id,
        guarded: false,
    };
    assert_eq!(verify(&placeholder).await, unissued);
    assert_eq!(
        verify(&placeholder).await,
        unissued,
        "discovery must not issue a credential"
    );
    let first = fetch().await;
    assert_eq!(verify(&placeholder).await, CredentialDecision::Unknown);
    let verified = CredentialDecision::Verified {
        instance_id: id,
        guarded: false,
    };
    assert_eq!(verify(&first).await, verified);
    let fixture = app.resolve::<CredentialFixture>().await;
    (fixture.reissue)(&*host, id).await.unwrap();
    assert_eq!(verify(&first).await, CredentialDecision::Unknown);
    let current = fetch().await;
    assert_eq!(verify(&current).await, verified);
    teardown(id).await;
    assert_eq!(verify(&current).await, CredentialDecision::Revoked);
    exec("DELETE FROM instances WHERE id = ?1", id).await;
    assert_eq!(verify(&current).await, CredentialDecision::InstanceDenied);
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_unavailable_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    let fetch = async || ask(&*host, NODE, CredentialRequest::Fetch { instance_id: id }).await;
    let CredentialDecision::Issued { credential, .. } = fetch().await else {
        panic!("expected a VM credential")
    };
    db::sql("DROP TABLE ai_router_instance_credentials")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert_eq!(fetch().await, CredentialDecision::Unavailable);
    assert_eq!(
        ask(&*host, NODE, CredentialRequest::Verify { credential }).await,
        CredentialDecision::Unavailable
    );
}
