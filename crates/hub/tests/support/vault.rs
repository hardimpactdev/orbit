use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::{Application, crypt::Encrypted, model::FillValue};
use orbit_ext_vault::{
    ApiKey, BwAdapter, Collection, DatabaseItem, Error, Field, Item, Vaultwarden,
};
use orbit_extension::{Host, OperationStatus};
use serde_json::{Value, json};
use tokio::sync::{Notify, oneshot};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    api::tests::{
        HubRequests, SERVING_NODE, TestState, assert_operations_hold_none_of, call, state,
    },
    bus::{Bus, fake::Agent},
    db,
};

const COLLECTION: Collection = Collection {
    id: Uuid::from_u128(1),
    organization_id: Uuid::from_u128(2),
};
const URL: &str = "https://vault.fixture.test";
const ACCOUNT: &str = "fixture@vault.fixture.test";
const CLIENT_ID: &str = "fixture-client-id";
const CLIENT_SECRET: &str = "fixture-client-secret";
const MASTER_PASSWORD: &str = "fixture-master-password";
const OWNER_PASSWORD: &str = "fixture-owner-password";
const USER_PASSWORD: &str = "fixture-user-password";
const ROTATED_PASSWORD: &str = "fixture-rotated-user-password";
const READER: &str = "database-user:1:reader";
const FIXTURE_SECRETS: &[&str] = &[
    URL,
    ACCOUNT,
    CLIENT_ID,
    CLIENT_SECRET,
    MASTER_PASSWORD,
    OWNER_PASSWORD,
    USER_PASSWORD,
    ROTATED_PASSWORD,
];

#[derive(Default)]
struct Fixture {
    items: BTreeMap<Uuid, (Item, String)>,
    trash: BTreeMap<Uuid, Item>,
    fail_delete: Option<Uuid>,
    /// The collection was deleted, or the account lost access to it.
    collection_gone: bool,
    sessions: usize,
    mutations: Vec<Mutation>,
}

#[derive(Debug, PartialEq, Eq)]
enum Mutation {
    Create(Uuid),
    Edit(Uuid),
    Delete(Uuid),
}

#[derive(Clone, Default)]
struct FakeBw {
    fixture: Arc<Mutex<Fixture>>,
    finished: Arc<Notify>,
    pause: Arc<Mutex<Option<Pause>>>,
}

struct Pause {
    entered: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

impl BwAdapter for FakeBw {
    fn run(
        &self,
        server: &str,
        work: &mut dyn FnMut(&mut dyn Vaultwarden) -> Result<(), Error>,
    ) -> Result<(), Error> {
        assert_eq!(server, URL);
        if let Some(pause) = self.pause.lock().unwrap().take() {
            pause.entered.send(()).unwrap();
            pause.resume.blocking_recv().unwrap();
        }
        let mut fixture = self.fixture.lock().unwrap();
        let result = work(&mut *fixture);
        fixture.sessions += 1;
        self.finished.notify_one();
        result
    }
}

fn remote_item(id: Uuid, source: Option<&str>) -> Item {
    let mut item = Item::new(id);
    item.organization_id = Some(COLLECTION.organization_id);
    item.collection_ids = vec![COLLECTION.id];
    item.source = source.map(str::to_owned);
    item
}

impl Fixture {
    fn write(&mut self, id: Uuid, item: &DatabaseItem<'_>) -> Item {
        let source = item
            .fields
            .iter()
            .find_map(|field| match field {
                Field::Text("orbit.source", value) => Some(*value),
                _ => None,
            })
            .unwrap();
        let password = item
            .fields
            .iter()
            .find_map(|field| match field {
                Field::Hidden("password", value) => Some(*value),
                _ => None,
            })
            .unwrap();
        let item = remote_item(id, Some(source));
        self.items.insert(id, (item.clone(), password.into()));
        item
    }

    fn find(&self, source: &str) -> Uuid {
        *self
            .items
            .iter()
            .find(|(_, (item, _))| item.source.as_deref() == Some(source))
            .unwrap()
            .0
    }
}

impl Vaultwarden for Fixture {
    fn login(&mut self, key: ApiKey<'_>) -> Result<(), Error> {
        assert_eq!(key.client_id, CLIENT_ID);
        assert_eq!(key.client_secret, CLIENT_SECRET);
        Ok(())
    }

    fn unlock(&mut self, password: &str) -> Result<(), Error> {
        assert_eq!(password, MASTER_PASSWORD);
        Ok(())
    }

    fn account_email(&mut self) -> Result<Zeroizing<String>, Error> {
        Ok(Zeroizing::new(ACCOUNT.into()))
    }

    fn list_collections(&mut self) -> Result<Vec<Collection>, Error> {
        if self.collection_gone {
            return Ok(Vec::new());
        }
        Ok(vec![COLLECTION])
    }

    fn list(&mut self, id: Uuid) -> Result<Vec<Item>, Error> {
        assert_eq!(id, COLLECTION.id);
        Ok(self.items.values().map(|(item, _)| item.clone()).collect())
    }

    fn list_trash(&mut self, id: Uuid) -> Result<Vec<Item>, Error> {
        assert_eq!(id, COLLECTION.id);
        Ok(self.trash.values().cloned().collect())
    }

    fn create(&mut self, collection: Collection, item: &DatabaseItem<'_>) -> Result<Item, Error> {
        assert_eq!(collection, COLLECTION);
        let id = Uuid::new_v4();
        self.mutations.push(Mutation::Create(id));
        Ok(self.write(id, item))
    }

    fn edit(
        &mut self,
        id: Uuid,
        organization: Uuid,
        item: &DatabaseItem<'_>,
    ) -> Result<Item, Error> {
        assert_eq!(organization, COLLECTION.organization_id);
        assert!(self.items.contains_key(&id));
        self.mutations.push(Mutation::Edit(id));
        Ok(self.write(id, item))
    }

    fn delete(&mut self, id: Uuid) -> Result<(), Error> {
        if self.fail_delete == Some(id) {
            self.fail_delete = None;
            return Err(Error::Timeout("delete"));
        }
        assert!(self.items.remove(&id).is_some() || self.trash.remove(&id).is_some());
        self.mutations.push(Mutation::Delete(id));
        Ok(())
    }

    fn sync(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

fn testing() -> Application {
    crate::app::with_mcp(
        crate::app::testing_builder(|s| {
            let agent = Agent::new(|_, _| Ok(json!({})));
            s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
        .with_services(|services| {
            let fake = FakeBw::default();
            services.instance(fake.clone());
            services.instance_as::<dyn BwAdapter>(Arc::new(fake));
        }),
    )
    .expect("MCP test Hub")
}

async fn encrypted(value: &str) -> Encrypted<String> {
    FillValue::<Encrypted<String>>::fill(value.to_owned())
        .await
        .unwrap()
}

async fn seed_connection() {
    db::sql("INSERT INTO database_servers (id, slug, driver, node, tag, port, status, created_at, updated_at, address)
             VALUES (1, 'pg', 'pgsql', (SELECT id FROM nodes WHERE name = ?1), '18', 5432, 'active', ?2, ?2, 'db.fixture.test')")
        .unwrap().bind(SERVING_NODE).bind(db::ts(Utc::now())).statement().await.unwrap();
    db::sql("INSERT INTO database_connections (id, slug, driver, server_id, database, username, password, status, created_at, updated_at)
             VALUES (1, 'reports', 'pgsql', 1, 'reports', 'owner', ?1, 'active', ?2, ?2)")
        .unwrap().bind(encrypted(OWNER_PASSWORD).await).bind(db::ts(Utc::now())).statement().await.unwrap();
}

async fn seed_database() {
    seed_connection().await;
    db::sql("INSERT INTO database_users (connection_id, username, password, read_only, replication, created_at)
             VALUES (1, 'reader', ?1, 1, 0, 't')")
        .unwrap().bind(encrypted(USER_PASSWORD).await).statement().await.unwrap();
}

fn setup_body() -> Value {
    json!({
        "url": URL, "account": ACCOUNT, "client_id": CLIENT_ID, "client_secret": CLIENT_SECRET,
        "master_password": MASTER_PASSWORD, "collection_id": COLLECTION.id,
    })
}

async fn mcp(app: &Application, method: &str, params: Value) -> Value {
    let response = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_str::<Value>(&response.text()).unwrap()["result"].take()
}

async fn tool(app: &Application, name: &str, arguments: Value) -> Value {
    let result = mcp(
        app,
        "tools/call",
        json!({"name": name, "arguments": arguments}),
    )
    .await;
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

async fn settled(app: &Application, body: &Value, kind: &str, status: OperationStatus) {
    assert_eq!(body["kind"], kind);
    assert_eq!(body["node"], SERVING_NODE);
    let id = body["id"].as_str().unwrap().parse().unwrap();
    let host = app.resolve::<dyn Host>().await;
    let operation = host
        .wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(operation.status, status, "{operation:?}");
}

#[laravel::test(app = testing)]
async fn vault_http_and_mcp_reconcile_and_teardown_with_redacted_activity(app: Application) {
    let state = state(&app).await;
    let body = setup_body();
    for (method, path, input) in [
        (Method::PUT, "/api/v1/vault", Some(body.clone())),
        (Method::GET, "/api/v1/vault", None),
        (Method::POST, "/api/v1/vault/sync", None),
        (Method::DELETE, "/api/v1/vault", None),
    ] {
        let (status, reply) = call(&state, method, path, input).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(reply["error"]["code"], "extension.disabled");
    }
    let disabled = tool(&app, "vault-status", json!({})).await;
    assert_eq!(disabled["status"], 409);
    assert_eq!(disabled["error"]["code"], "extension.disabled");
    assert_eq!(
        app.post("/api/v1/extensions/vault/enable").await.status(),
        StatusCode::OK
    );
    let listed = mcp(&app, "tools/list", json!({})).await;
    for name in ["vault-setup", "vault-status", "vault-sync", "vault-destroy"] {
        assert!(
            listed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == name),
            "{name}"
        );
    }
    assert_eq!(
        tool(&app, "vault-status", json!({})).await["data"]["configured"],
        false
    );

    let setup = tool(&app, "vault-setup", body).await;
    settled(
        &app,
        &setup["operation"],
        "vault.setup",
        OperationStatus::Succeeded,
    )
    .await;
    seed_database().await;
    let host = app.resolve::<dyn Host>().await;
    let lock = host.try_lock("vault", "collection").unwrap();
    let (status, busy) = call(&state, Method::POST, "/api/v1/vault/sync", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(busy["error"]["code"], "extension.busy");
    drop(lock);

    let fake = app.resolve::<FakeBw>().await;
    let recovered = Uuid::from_u128(5);
    fake.fixture.lock().unwrap().items.insert(
        recovered,
        (
            remote_item(recovered, Some("database-connection:1")),
            String::new(),
        ),
    );
    let keyed_sync = || {
        app.post("/api/v1/vault/sync")
            .header("idempotency-key", "first-vault-sync")
    };
    let started = keyed_sync().await;
    assert_eq!(started.status(), StatusCode::ACCEPTED);
    let started: Value = serde_json::from_str(&started.text()).unwrap();
    settled(
        &app,
        &started["data"],
        "vault.sync",
        OperationStatus::Succeeded,
    )
    .await;
    assert_eq!(
        app.post("/api/v1/extensions/vault/disable").await.status(),
        StatusCode::OK
    );
    let replay = keyed_sync().await;
    assert_eq!(replay.status(), StatusCode::CONFLICT);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.text()).unwrap()["error"]["code"],
        "extension.disabled",
    );
    assert_eq!(
        app.post("/api/v1/extensions/vault/enable").await.status(),
        StatusCode::OK
    );
    let unrelated = Uuid::from_u128(3);
    let orphan = Uuid::from_u128(4);
    let (owner, user) = {
        let mut fixture = fake.fixture.lock().unwrap();
        let owner = fixture.find("database-connection:1");
        assert_eq!(owner, recovered);
        let user = fixture.find("database-user:1:reader");
        fixture.items.get_mut(&owner).unwrap().0.source = None;
        fixture.items.get_mut(&owner).unwrap().1 = "remote drift".into();
        let mut trashed = fixture.items.remove(&user).unwrap().0;
        trashed.source = None;
        fixture.trash.insert(user, trashed);
        fixture
            .items
            .insert(unrelated, (remote_item(unrelated, None), String::new()));
        fixture.items.insert(
            orphan,
            (
                remote_item(orphan, Some("database-connection:999")),
                String::new(),
            ),
        );
        (owner, user)
    };
    db::sql("UPDATE database_users SET password = ?1")
        .unwrap()
        .bind(encrypted(ROTATED_PASSWORD).await)
        .statement()
        .await
        .unwrap();
    let started = tool(&app, "vault-sync", json!({})).await;
    settled(
        &app,
        &started["operation"],
        "vault.sync",
        OperationStatus::Succeeded,
    )
    .await;
    {
        let mut fixture = fake.fixture.lock().unwrap();
        assert_eq!(fixture.find("database-connection:1"), owner);
        assert_eq!(fixture.items[&owner].1, OWNER_PASSWORD);
        assert!(!fixture.trash.contains_key(&user));
        let new_user = fixture.find("database-user:1:reader");
        assert_ne!(new_user, user);
        assert_eq!(fixture.items[&new_user].1, ROTATED_PASSWORD);
        assert!(!fixture.items.contains_key(&orphan));
        fixture.fail_delete = Some(new_user);
    }
    let configured = tool(&app, "vault-status", json!({})).await;
    assert_eq!(configured["data"]["configured"], true);
    assert_eq!(configured["data"]["items"], 2);
    assert!(configured["data"]["last_synced_at"].is_string());

    let started = tool(&app, "vault-destroy", json!({})).await;
    settled(
        &app,
        &started["operation"],
        "vault.teardown",
        OperationStatus::Failed,
    )
    .await;
    assert_eq!(
        tool(&app, "vault-status", json!({})).await["data"]["configured"],
        true
    );
    let started = tool(&app, "vault-destroy", json!({})).await;
    settled(
        &app,
        &started["operation"],
        "vault.teardown",
        OperationStatus::Succeeded,
    )
    .await;
    assert_eq!(
        fake.fixture
            .lock()
            .unwrap()
            .items
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![unrelated]
    );
    let (_, cleared) = call(&state, Method::GET, "/api/v1/vault", None).await;
    assert_eq!(
        cleared["data"],
        json!({
            "configured": false, "items": 0, "last_synced_at": null, "last_error": null,
        })
    );

    assert_operations_hold_none_of(FIXTURE_SECRETS).await;
    let audit = app.get("/api/v1/activities?command=vault%3Asetup").await;
    assert_eq!(audit.status(), StatusCode::OK);
    let audit: Value = serde_json::from_str(&audit.text()).unwrap();
    let writes = audit["data"].as_array().unwrap();
    assert!(
        writes
            .iter()
            .any(|row| row["operation_id"] == setup["operation"]["id"])
    );
    assert!(
        writes
            .iter()
            .all(|row| row["properties"]["input"].is_null())
    );
    for secret in FIXTURE_SECRETS {
        assert!(!audit.to_string().contains(secret));
        assert!(!configured.to_string().contains(secret));
        assert!(!setup.to_string().contains(secret));
    }
}

#[laravel::test(app = testing)]
async fn vault_destroy_force_clears_hub_state_when_the_collection_is_gone(app: Application) {
    let state = state(&app).await;
    assert_eq!(
        app.post("/api/v1/extensions/vault/enable").await.status(),
        StatusCode::OK
    );
    let setup = tool(&app, "vault-setup", setup_body()).await;
    settled(
        &app,
        &setup["operation"],
        "vault.setup",
        OperationStatus::Succeeded,
    )
    .await;
    seed_database().await;
    let synced = tool(&app, "vault-sync", json!({})).await;
    settled(
        &app,
        &synced["operation"],
        "vault.sync",
        OperationStatus::Succeeded,
    )
    .await;
    let fake = app.resolve::<FakeBw>().await;
    fake.fixture.lock().unwrap().collection_gone = true;

    let (status, invalid) = call(
        &state,
        Method::DELETE,
        "/api/v1/vault",
        Some(json!({"force": "yes"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}");
    assert_eq!(invalid["error"]["code"], "validation.failed");

    // Without force the setup stays so a passing outage can be retried.
    let (status, started) = call(&state, Method::DELETE, "/api/v1/vault", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    settled(
        &app,
        &started["data"],
        "vault.teardown",
        OperationStatus::Failed,
    )
    .await;
    assert_eq!(
        tool(&app, "vault-status", json!({})).await["data"]["configured"],
        true
    );

    let started = tool(&app, "vault-destroy", json!({"force": true})).await;
    settled(
        &app,
        &started["operation"],
        "vault.teardown",
        OperationStatus::Succeeded,
    )
    .await;
    let (_, cleared) = call(&state, Method::GET, "/api/v1/vault", None).await;
    assert_eq!(
        cleared["data"],
        json!({
            "configured": false, "items": 0, "last_synced_at": null, "last_error": null,
        })
    );
    // The unreachable items stay in Vaultwarden.
    assert_eq!(fake.fixture.lock().unwrap().items.len(), 2);
    assert_operations_hold_none_of(FIXTURE_SECRETS).await;
}

async fn lifecycle_setup(app: &Application) -> TestState {
    let s = state(app).await;
    assert_eq!(
        app.post("/api/v1/extensions/vault/enable").await.status(),
        StatusCode::OK
    );
    let setup = tool(app, "vault-setup", setup_body()).await;
    settled(
        app,
        &setup["operation"],
        "vault.setup",
        OperationStatus::Succeeded,
    )
    .await;
    seed_connection().await;
    db::set_role(SERVING_NODE, "database", "active", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(SERVING_NODE, &agent.seal_key(SERVING_NODE))
        .await
        .unwrap();
    crate::presence::test_seen(SERVING_NODE, "0.1.0", Utc::now())
        .await
        .unwrap();
    db::databases::root_password(1, "fixture-admin-secret")
        .await
        .unwrap();
    s
}

async fn save_user(s: &TestState, username: &str, password: &str) {
    let (status, reply) = call(
        s,
        Method::POST,
        "/api/v1/database-connections/reports/users",
        Some(json!({"username": username, "password": password})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    settled(
        &s.app,
        &reply["data"],
        "database_user.create",
        OperationStatus::Succeeded,
    )
    .await;
}

async fn destroy_connection(s: &TestState, slug: &str) {
    let (status, reply) = call(
        s,
        Method::DELETE,
        &format!("/api/v1/database-connections/{slug}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    settled(
        &s.app,
        &reply["data"],
        "database.destroy",
        OperationStatus::Succeeded,
    )
    .await;
}

async fn synced(app: &Application, fake: &FakeBw, sessions: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.fixture.lock().unwrap().sessions < sessions {
            fake.finished.notified().await;
        }
        // The adapter returns before the worker commits its mappings and status.
        let host = app.resolve::<dyn Host>().await;
        let _lock = host.lock("vault", "collection").await.unwrap();
        assert_eq!(fake.fixture.lock().unwrap().sessions, sessions);
    })
    .await
    .expect("Vault sync finished");
}

fn owner_requests() -> [(&'static str, &'static str, Value); 2] {
    [
        (
            "/api/v1/database-connections",
            "database.create",
            json!({"slug": "new-app", "server": "pg"}),
        ),
        (
            "/api/v1/database-connections/register",
            "database.register",
            json!({
                "slug": "existing-app", "server": "pg", "database": "existing_app",
                "username": "existing_owner", "password": OWNER_PASSWORD,
            }),
        ),
    ]
}

async fn provision_owner(
    s: &TestState,
    path: &str,
    kind: &str,
    body: Value,
) -> db::databases::Database {
    let slug = body["slug"].as_str().unwrap().to_owned();
    let (status, reply) = call(s, Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    settled(&s.app, &reply["data"], kind, OperationStatus::Succeeded).await;
    db::databases::get_database(&slug).await.unwrap().unwrap()
}

#[laravel::test(app = testing)]
async fn vault_database_owner_lifecycle_syncs_and_deletes_items(app: Application) {
    let s = lifecycle_setup(&app).await;
    let fake = app.resolve::<FakeBw>().await;
    let mut mutations = Vec::new();
    for (index, (path, kind, body)) in owner_requests().into_iter().enumerate() {
        let connection = provision_owner(&s, path, kind, body).await;
        let source = format!("database-connection:{}", connection.id);
        let sessions = 2 + index * 2;
        synced(&app, &fake, sessions).await;
        let item = {
            let fixture = fake.fixture.lock().unwrap();
            let id = fixture.find(&source);
            assert_eq!(fixture.items[&id].1, connection.password.as_str());
            mutations.push(Mutation::Create(id));
            assert_eq!(fixture.mutations, mutations);
            id
        };

        destroy_connection(&s, &connection.slug).await;
        synced(&app, &fake, sessions + 1).await;
        let fixture = fake.fixture.lock().unwrap();
        assert!(fixture.items.is_empty());
        mutations.push(Mutation::Delete(item));
        assert_eq!(fixture.mutations, mutations);
    }
}

#[laravel::test(app = testing)]
async fn vault_database_owner_lifecycle_does_nothing_while_disabled(app: Application) {
    let s = lifecycle_setup(&app).await;
    assert_eq!(
        app.post("/api/v1/extensions/vault/disable").await.status(),
        StatusCode::OK
    );
    let fake = app.resolve::<FakeBw>().await;
    for (path, kind, body) in owner_requests() {
        let connection = provision_owner(&s, path, kind, body).await;
        let source = format!("database-connection:{}", connection.id);
        let id = Uuid::new_v4();
        {
            let mut fixture = fake.fixture.lock().unwrap();
            assert!(fixture.mutations.is_empty());
            fixture
                .items
                .insert(id, (remote_item(id, Some(&source)), OWNER_PASSWORD.into()));
        }
        destroy_connection(&s, &connection.slug).await;
        let mut fixture = fake.fixture.lock().unwrap();
        assert!(fixture.items.remove(&id).is_some());
        assert_eq!(fixture.sessions, 1, "only Vault setup opened a session");
        assert!(fixture.mutations.is_empty());
    }
}

#[laravel::test(app = testing)]
async fn vault_database_user_lifecycle_writes_only_the_changed_item(app: Application) {
    let s = lifecycle_setup(&app).await;
    let fake = app.resolve::<FakeBw>().await;
    let owner = Uuid::from_u128(5);
    fake.fixture.lock().unwrap().items.insert(
        owner,
        (
            remote_item(owner, Some("database-connection:1")),
            OWNER_PASSWORD.into(),
        ),
    );

    save_user(&s, "reader", USER_PASSWORD).await;
    synced(&app, &fake, 2).await;
    let reader = {
        let fixture = fake.fixture.lock().unwrap();
        let id = fixture.find(READER);
        assert_eq!(fixture.items[&id].1, USER_PASSWORD);
        assert_eq!(fixture.mutations, [Mutation::Create(id)]);
        id
    };

    save_user(&s, "reader", ROTATED_PASSWORD).await;
    synced(&app, &fake, 3).await;
    {
        let fixture = fake.fixture.lock().unwrap();
        assert_eq!(fixture.items[&reader].1, ROTATED_PASSWORD);
        assert_eq!(
            fixture.mutations,
            [Mutation::Create(reader), Mutation::Edit(reader)]
        );
    }

    destroy_connection(&s, "reports").await;
    synced(&app, &fake, 4).await;
    {
        let fixture = fake.fixture.lock().unwrap();
        assert!(fixture.items.is_empty());
        assert_eq!(
            fixture.mutations,
            [
                Mutation::Create(reader),
                Mutation::Edit(reader),
                Mutation::Delete(owner),
                Mutation::Delete(reader)
            ]
        );
    }
    let status = tool(&app, "vault-status", json!({})).await;
    assert_eq!(status["data"]["items"], 0);
    assert!(status["data"]["last_synced_at"].is_string());
    assert_operations_hold_none_of(FIXTURE_SECRETS).await;
}

#[laravel::test(app = testing)]
async fn vault_database_user_lifecycle_does_nothing_while_disabled(app: Application) {
    let s = lifecycle_setup(&app).await;
    assert_eq!(
        app.post("/api/v1/extensions/vault/disable").await.status(),
        StatusCode::OK
    );
    save_user(&s, "reader", USER_PASSWORD).await;
    save_user(&s, "reader", ROTATED_PASSWORD).await;
    destroy_connection(&s, "reports").await;
    let fake = app.resolve::<FakeBw>().await;
    let fixture = fake.fixture.lock().unwrap();
    assert_eq!(fixture.sessions, 1, "only Vault setup opened a session");
    assert!(fixture.mutations.is_empty());
}

#[laravel::test(app = testing)]
async fn vault_database_user_mutations_coalesce_during_a_sync(app: Application) {
    let s = lifecycle_setup(&app).await;
    let fake = app.resolve::<FakeBw>().await;
    let (entered, waiting) = oneshot::channel();
    let (resume, paused) = oneshot::channel();
    *fake.pause.lock().unwrap() = Some(Pause {
        entered,
        resume: paused,
    });
    save_user(&s, "reader", USER_PASSWORD).await;
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();

    let (status, reply) = call(&s, Method::POST, "/api/v1/vault/sync", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(reply["error"]["code"], "extension.busy");
    save_user(&s, "reader", "fixture-intermediate-password").await;
    save_user(&s, "reader", ROTATED_PASSWORD).await;
    save_user(&s, "viewer", USER_PASSWORD).await;
    resume.send(()).unwrap();

    synced(&app, &fake, 3).await;
    let fixture = fake.fixture.lock().unwrap();
    let reader = fixture.find(READER);
    let viewer = fixture.find("database-user:1:viewer");
    assert_eq!(fixture.items[&reader].1, ROTATED_PASSWORD);
    assert_eq!(fixture.items[&viewer].1, USER_PASSWORD);
    assert_eq!(
        fixture.mutations,
        [
            Mutation::Create(reader),
            Mutation::Edit(reader),
            Mutation::Create(viewer)
        ]
    );
}

#[laravel::test(app = testing)]
async fn vault_database_user_sync_failure_is_visible_until_manual_repair(app: Application) {
    let s = lifecycle_setup(&app).await;
    let fake = app.resolve::<FakeBw>().await;
    save_user(&s, "reader", USER_PASSWORD).await;
    synced(&app, &fake, 2).await;
    let id = {
        let mut fixture = fake.fixture.lock().unwrap();
        let id = fixture.find(READER);
        fixture.fail_delete = Some(id);
        id
    };

    destroy_connection(&s, "reports").await;
    synced(&app, &fake, 3).await;
    let status = tool(&app, "vault-status", json!({})).await;
    assert_eq!(status["data"]["last_error"], "vault.bw_failed");
    assert_eq!(status["data"]["items"], 1);

    let retry = tool(&app, "vault-sync", json!({})).await;
    settled(
        &app,
        &retry["operation"],
        "vault.sync",
        OperationStatus::Succeeded,
    )
    .await;
    synced(&app, &fake, 4).await;
    let status = tool(&app, "vault-status", json!({})).await;
    assert!(status["data"]["last_error"].is_null());
    assert_eq!(status["data"]["items"], 0);
    let fixture = fake.fixture.lock().unwrap();
    assert!(fixture.items.is_empty());
    assert_eq!(
        fixture.mutations,
        [Mutation::Create(id), Mutation::Delete(id)]
    );
}
