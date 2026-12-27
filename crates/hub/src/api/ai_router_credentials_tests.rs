//! Hub-issued per-Instance AI Router credentials, asked for as a Linux node does: over the message bus, with the Hub's own
//! database and extension host behind it.
//! - each Instance (`default` and its siblings) gets its own random credential, never derived from a node seed, and a
//!   repeated fetch returns the same one, also after the node's key changes;
//! - the state the node gets admits exactly the active credentials of its own Instances, a restricted task Instance's
//!   like any other;
//! - a revocation is durable: repeated fetches and states see it; siblings and `default` keep working;
//! - an Instance destroy revokes its credential through the extension's teardown;
//! - production Instances and other nodes' Instances get no credential.

use chrono::Utc;
use laravel::{Application, crypt::Encrypted, model::FillValue};
use orbit_ai_forwarder::{
    Access, Admission, CredentialDecision, CredentialRequest, InstanceCredential,
};
use orbit_bus_client::Client;
use orbit_bus_proto::fleet;
use orbit_extension::Host;
use orbit_hub_core::testing::AiRouterFixture;
use orbit_proto::node_key::NodeKey;

use crate::{AppState, db, live_bus::LiveBus};

const NODE: &str = "credential-node";
const OTHER: &str = "credential-other";

/// The agent of a node, on its own connection to the bus.
pub(super) struct Agent {
    pub client: Client,
    pub node: &'static str,
}

impl Agent {
    /// Asks the Hub for the credential of Instance `id`.
    pub async fn fetch(&self, id: i64) -> CredentialDecision {
        let subject = fleet::to_hub(orbit_proto::ask::MODEL_CREDENTIAL, self.node);
        let request = serde_json::to_vec(&CredentialRequest { instance_id: id }).unwrap();
        let limit = std::time::Duration::from_secs(8);
        let answer = self.client.call(&subject, request.into(), limit).await;
        serde_json::from_slice(&answer.unwrap()).unwrap()
    }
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
async fn fleet(live: &LiveBus, state: &AppState) -> ([Agent; 2], (i64, i64, i64)) {
    let now = Utc::now();
    for node in [NODE, OTHER] {
        db::insert_node(node, "10.44.0.42", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role(node, "app-dev", "active", now).await.unwrap();
    }
    let default =
        orbit_hub_test_support::instance_on(NODE, "credentials", "laravel-app", "active").await;
    let instances = (
        default,
        sibling(default, "feature-a").await,
        sibling(default, "feature-b").await,
    );
    let agent = async |node| {
        let key = NodeKey::generate().unwrap();
        let client = live.enroll(state, node, &key).await;
        Agent { client, node }
    };
    ([agent(NODE).await, agent(OTHER).await], instances)
}

async fn issued(node: &Agent, id: i64) -> InstanceCredential {
    match node.fetch(id).await {
        CredentialDecision::Issued {
            instance_id,
            credential,
        } => {
            assert_eq!(instance_id, id);
            credential
        }
        other => panic!("Instance {id}: {other:?}"),
    }
}

/// Whether `node` admits `credential` with the state the Hub gives it now.
async fn admission(node: &str, credential: &InstanceCredential) -> Admission {
    let host = laravel::resolve::<dyn Host>().await.unwrap();
    let fixture = laravel::resolve::<AiRouterFixture>().await.unwrap();
    let access = Access::default();
    access.replace((fixture.state)(&*host, node).await.unwrap());
    access.admit(credential)
}

/// Destroys the Instance's extension state as an Instance destroy does, through the registry.
async fn teardown(id: i64) {
    for extension in crate::extensions::registry().iter() {
        extension.teardown_instance(id).await.unwrap();
    }
}

#[laravel::test(app = crate::app::testing)]
async fn proxy_merge_disabled_models_keep_linux_credentials(app: Application) {
    let state = (*app.resolve::<AppState>().await).clone();
    let live = LiveBus::start(&state).await;
    let ([node, _], (id, _, _)) = fleet(&live, &state).await;
    // A fresh Hub must serve Linux credentials before any model setup.
    crate::extensions::reconcile_runtime("ai-router").await;
    let key = issued(&node, id).await;
    enable_models().await;
    assert_eq!(issued(&node, id).await, key);
    crate::api::extensions::disable("ai-router").await.unwrap();
    assert_eq!(issued(&node, id).await, key);
    assert_eq!(admission(NODE, &key).await, Admission::Admitted(id));
}

/// The node asks for its state again on every notice, and for the credentials of its Instances after that. Asking for one
/// that is known must not bring the next notice.
#[laravel::test(app = crate::app::testing)]
async fn a_credential_the_node_knows_already_brings_no_notice(app: Application) {
    let state = (*app.resolve::<AppState>().await).clone();
    let live = LiveBus::start(&state).await;
    let ([node, _], (source, ..)) = fleet(&live, &state).await;
    // The Hub remembers by ID whom it told, and other tests of this process have the low ones.
    let [default, first] = [900_001, 900_002];
    for id in [default, first] {
        db::sql(
            "INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             SELECT ?2, project_id, node, 'copy-' || ?2, 'active', created_at, updated_at FROM instances WHERE id = ?1",
        )
        .unwrap()
        .bind(source)
        .bind(id)
        .statement()
        .await
        .unwrap();
    }
    crate::extensions::reconcile_runtime("ai-router").await;
    let subject = format!("node.{NODE}.notice.*");
    let mut notices = node.client.subscribe(&subject).await.unwrap();
    let mut heard = async || {
        let limit = std::time::Duration::from_millis(500);
        tokio::time::timeout(limit, notices.next()).await.is_ok()
    };
    while heard().await {}
    let key = issued(&node, default).await;
    assert!(heard().await, "a new credential is news");
    while heard().await {}
    for _ in 0..5 {
        assert_eq!(issued(&node, default).await, key);
    }
    assert!(!heard().await);
    issued(&node, first).await;
    assert!(heard().await);
}

#[laravel::test(app = crate::app::testing)]
async fn ai_router_credentials_are_random_per_instance_and_revocation_is_durable(app: Application) {
    let state = (*app.resolve::<AppState>().await).clone();
    let live = LiveBus::start(&state).await;
    let ([node, other], (default, first, second)) = fleet(&live, &state).await;
    enable_models().await;
    crate::extensions::reconcile_runtime("ai-router").await;

    let default_key = issued(&node, default).await;
    let first_key = issued(&node, first).await;
    let second_key = issued(&node, second).await;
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
    // key changes: the credential has nothing to do with the seed.
    db::set_node_key(NODE, &NodeKey::generate().unwrap().public())
        .await
        .unwrap();
    assert_eq!(issued(&node, first).await, first_key);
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
        admission(NODE, &first_key).await,
        Admission::Admitted(first)
    );
    // Another node holds no credential of this one, and a forged one admits nothing.
    assert_eq!(admission(OTHER, &first_key).await, Admission::Refused);
    let forged = InstanceCredential::new(format!("instance-{first}.{}", "A".repeat(43)));
    assert_eq!(admission(NODE, &forged).await, Admission::Refused);
    assert_eq!(other.fetch(first).await, CredentialDecision::InstanceDenied);

    teardown(first).await;
    for _ in 0..3 {
        assert_eq!(node.fetch(first).await, CredentialDecision::Revoked);
        assert_eq!(admission(NODE, &first_key).await, Admission::Refused);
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
    assert_eq!(issued(&node, default).await, default_key);
    assert_eq!(issued(&node, second).await, second_key);
    assert_eq!(
        admission(NODE, &second_key).await,
        Admission::Admitted(second)
    );

    // A revocation recorded before any issue holds too.
    let third = sibling(default, "feature-c").await;
    teardown(third).await;
    assert_eq!(node.fetch(third).await, CredentialDecision::Revoked);
}

#[laravel::test(app = crate::app::testing)]
async fn ai_router_credentials_admit_a_task_instance_and_never_a_production_one(app: Application) {
    let state = (*app.resolve::<AppState>().await).clone();
    let live = LiveBus::start(&state).await;
    let ([node, _], (default, task, _)) = fleet(&live, &state).await;
    enable_models().await;
    crate::extensions::reconcile_runtime("ai-router").await;
    exec(
        "INSERT INTO instance_restricted_guests (instance_id) VALUES (?1)",
        task,
    )
    .await;
    for id in [default, task] {
        let key = issued(&node, id).await;
        assert_eq!(admission(NODE, &key).await, Admission::Admitted(id));
    }

    // A production Instance never gets a credential, and keeps none.
    let key = issued(&node, default).await;
    exec(
        "UPDATE instances SET kind = 'production' WHERE id = ?1",
        default,
    )
    .await;
    assert_eq!(
        node.fetch(default).await,
        CredentialDecision::InstanceDenied
    );
    assert_eq!(admission(NODE, &key).await, Admission::Refused);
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

async fn ask(host: &dyn Host, node: &str, id: i64) -> CredentialDecision {
    let fixture = laravel::resolve::<AiRouterFixture>().await.unwrap();
    let request = CredentialRequest { instance_id: id };
    (fixture.credential)(host, node, request).await
}

#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_fetch_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    let fetch = async |node: &str| ask(&*host, node, id).await;
    // A Mac runs Instances once it holds a task clone, and gets credentials only while models are on.
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 0);
    assert_eq!(fetch(NODE).await, CredentialDecision::InstanceDenied);
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 1);
    assert_eq!(fetch(NODE).await, CredentialDecision::Unavailable);
    enable_models().await;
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
    } = first
    else {
        panic!("expected a VM credential")
    };
    assert_eq!(instance_id, id);
    assert_eq!(credential.instance_id(), Some(id));
    assert_eq!(admission(NODE, &credential).await, Admission::Admitted(id));
    assert_eq!(
        admission("another-mac", &credential).await,
        Admission::Refused
    );
    let sibling_id = sibling(id, "task-two").await;
    db::instances::set_vm_template(sibling_id, "mac-base")
        .await
        .unwrap();
    exec("UPDATE instances SET kind = 'production' WHERE id = ?1", id).await;
    assert_eq!(admission(NODE, &credential).await, Admission::Refused);
    assert_eq!(fetch(NODE).await, CredentialDecision::InstanceDenied);
}

/// A clone from before the Hub issued credentials keeps its seed placeholder until its first credential.
#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_state_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    enable_models().await;
    let fetch = async || {
        let CredentialDecision::Issued { credential, .. } = ask(&*host, NODE, id).await else {
            panic!("expected a VM credential")
        };
        credential
    };
    let placeholder = InstanceCredential::new(orbit_ai_forwarder::placeholder(
        "seed",
        &format!("instance-{id}"),
    ));
    for _ in 0..2 {
        // Reading the state never issues a credential.
        assert_eq!(admission(NODE, &placeholder).await, Admission::Unissued(id));
    }
    let first = fetch().await;
    assert_eq!(admission(NODE, &placeholder).await, Admission::Refused);
    assert_eq!(admission(NODE, &first).await, Admission::Admitted(id));
    let fixture = app.resolve::<AiRouterFixture>().await;
    (fixture.reissue)(&*host, id).await.unwrap();
    assert_eq!(admission(NODE, &first).await, Admission::Refused);
    let current = fetch().await;
    assert_eq!(admission(NODE, &current).await, Admission::Admitted(id));
    teardown(id).await;
    assert_eq!(admission(NODE, &current).await, Admission::Refused);
    assert_eq!(admission(NODE, &placeholder).await, Admission::Refused);
    exec("DELETE FROM instances WHERE id = ?1", id).await;
    assert_eq!(admission(NODE, &current).await, Admission::Refused);
    assert_eq!(host.node(NODE).await.unwrap().unwrap().task_vm_count, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn mac_credential_api_unavailable_offline(app: Application) {
    let host = app.resolve::<dyn Host>().await;
    let id = mac_instance(NODE).await;
    db::instances::set_vm_template(id, "mac-base")
        .await
        .unwrap();
    enable_models().await;
    assert!(matches!(
        ask(&*host, NODE, id).await,
        CredentialDecision::Issued { .. }
    ));
    db::sql("DROP TABLE ai_router_instance_credentials")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert_eq!(ask(&*host, NODE, id).await, CredentialDecision::Unavailable);
    // No state at all, rather than one without credentials: the node keeps what it has.
    let fixture = app.resolve::<AiRouterFixture>().await;
    assert!((fixture.state)(&*host, NODE).await.is_err());
}
