use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{Method, StatusCode};
use laravel::{Application, crypt::Encrypted, model::FillValue};
use orbit_ext_vault::{
    ApiKey, BwAdapter, Collection, DatabaseItem, Error, Field, Item, Vaultwarden,
};
use orbit_extension::{Host, OperationStatus};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    api::tests::{GatewayRequests, SERVING_NODE, assert_operations_hold_none_of, call, state},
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
}

#[derive(Clone, Default)]
struct FakeBw(Arc<Mutex<Fixture>>);

impl BwAdapter for FakeBw {
    fn run(
        &self,
        server: &str,
        work: &mut dyn FnMut(&mut dyn Vaultwarden) -> Result<(), Error>,
    ) -> Result<(), Error> {
        assert_eq!(server, URL);
        work(&mut *self.0.lock().unwrap())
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
        Ok(self.write(Uuid::new_v4(), item))
    }

    fn edit(
        &mut self,
        id: Uuid,
        organization: Uuid,
        item: &DatabaseItem<'_>,
    ) -> Result<Item, Error> {
        assert_eq!(organization, COLLECTION.organization_id);
        assert!(self.items.contains_key(&id));
        Ok(self.write(id, item))
    }

    fn delete(&mut self, id: Uuid) -> Result<(), Error> {
        if self.fail_delete == Some(id) {
            self.fail_delete = None;
            return Err(Error::Timeout("delete"));
        }
        assert!(self.items.remove(&id).is_some() || self.trash.remove(&id).is_some());
        Ok(())
    }

    fn sync(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

fn testing() -> Application {
    crate::app::with_mcp(
        crate::app::testing_builder(|_| {}).with_services(|services| {
            let fake = FakeBw::default();
            services.instance(fake.clone());
            services.instance_as::<dyn BwAdapter>(Arc::new(fake));
        }),
    )
    .expect("MCP test Gateway")
}

async fn encrypted(value: &str) -> Encrypted<String> {
    FillValue::<Encrypted<String>>::fill(value.to_owned())
        .await
        .unwrap()
}

async fn seed_database() {
    db::sql("INSERT INTO database_servers (id, slug, driver, node, tag, port, status, created_at, updated_at, address)
             VALUES (1, 'pg', 'pgsql', ?1, '18', 5432, 'active', 't', 't', 'db.fixture.test')")
        .unwrap().bind(SERVING_NODE).statement().await.unwrap();
    db::sql("INSERT INTO database_connections (id, slug, driver, server_id, database, username, password, status, created_at, updated_at)
             VALUES (1, 'reports', 'pgsql', 1, 'reports', 'owner', ?1, 'active', 't', 't')")
        .unwrap().bind(encrypted(OWNER_PASSWORD).await).statement().await.unwrap();
    db::sql("INSERT INTO database_users (connection_id, username, password, read_only, replication, created_at)
             VALUES (1, 'reader', ?1, 1, 0, 't')")
        .unwrap().bind(encrypted(USER_PASSWORD).await).statement().await.unwrap();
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
    let body = json!({
        "url": URL, "account": ACCOUNT, "client_id": CLIENT_ID, "client_secret": CLIENT_SECRET,
        "master_password": MASTER_PASSWORD, "collection_id": COLLECTION.id,
    });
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
    fake.0.lock().unwrap().items.insert(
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
        let mut fixture = fake.0.lock().unwrap();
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
        let mut fixture = fake.0.lock().unwrap();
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
        fake.0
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
