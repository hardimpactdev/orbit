//! Exercise the public migration workflow against a local Gateway API fixture.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use orbit_sqlite_migrate::{Gateway, Migration, MigrationError, Stage};
use serde_json::{Value, json};
use sqlx::{ConnectOptions as _, sqlite::SqliteConnectOptions};
use tokio::net::TcpListener;
use uuid::Uuid;

const CREATE: Uuid = Uuid::from_u128(1);
const IMPORT: Uuid = Uuid::from_u128(2);
const ATTACH: Uuid = Uuid::from_u128(3);

#[derive(Clone, Default)]
struct Mock {
    events: Arc<Mutex<Vec<String>>>,
    refuse_import: bool,
    wrong_server: bool,
}

impl Mock {
    fn record(&self, event: String) {
        self.events.lock().expect("lock mock events").push(event);
    }
}

async fn route(State(mock): State<Mock>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    mock.record(format!("{} {path}", request.method()));
    let response = match path.as_str() {
        "/api/v1/database-servers/pg" => {
            let driver = if mock.wrong_server { "mysql" } else { "pgsql" };
            (
                StatusCode::OK,
                json!({"status":"active","driver":driver,"tag":"18"}),
            )
        }
        "/api/v1/database-connections" => {
            let bytes = to_bytes(request.into_body(), 4096)
                .await
                .expect("read create body");
            let body: Value = serde_json::from_slice(&bytes).expect("JSON create body");
            assert_eq!(
                body,
                json!({"slug":"new-db","server":"pg","locale":"C"}),
                "create an empty managed database using binary collation"
            );
            (
                StatusCode::ACCEPTED,
                json!({"id":CREATE,"status":"running"}),
            )
        }
        "/api/v1/database-connections/new-db/import" => {
            let bytes = to_bytes(request.into_body(), 4096)
                .await
                .expect("read streamed dump");
            let sql = std::str::from_utf8(&bytes).expect("dump is UTF-8");
            assert!(
                sql.contains(r#"INSERT INTO public."migrations" VALUES (5)"#),
                "send the converted migration history"
            );
            (
                StatusCode::ACCEPTED,
                json!({"id":IMPORT,"status":"running"}),
            )
        }
        "/api/v1/instances/42/database-connections/new-db" => {
            let bytes = to_bytes(request.into_body(), 4096)
                .await
                .expect("read attach body");
            let body: Value = serde_json::from_slice(&bytes).expect("JSON attach body");
            assert_eq!(
                body,
                json!({"prefix":"DB","replace":true}),
                "replace the application's database settings"
            );
            (
                StatusCode::ACCEPTED,
                json!({"id":ATTACH,"status":"running"}),
            )
        }
        _ => {
            let id = Uuid::parse_str(
                path.strip_prefix("/api/v1/operations/")
                    .expect("operations path"),
            )
            .expect("operation ID");
            let status = if id == IMPORT && mock.refuse_import {
                "failed"
            } else {
                "succeeded"
            };
            (StatusCode::OK, json!({"id":id,"status":status}))
        }
    };
    (response.0, Json(json!({"data":response.1}))).into_response()
}

const TARGET: Migration<'_> = Migration {
    database: "new-db",
    server: "pg",
    instance_id: 42,
};

async fn gateway(mock: Mock) -> (Gateway, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test HTTP server");
    let origin = format!(
        "http://{}",
        listener.local_addr().expect("test server address")
    );
    let task = tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(route).with_state(mock))
            .await
            .expect("serve mock Gateway");
    });
    (Gateway::new(&origin).expect("Gateway client"), task)
}

async fn snapshot(ddl: &str) -> tempfile::NamedTempFile {
    let fixture = tempfile::NamedTempFile::new().expect("temporary SQLite file");
    let mut sqlite = SqliteConnectOptions::new()
        .filename(fixture.path())
        .connect()
        .await
        .expect("open SQLite file");
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
        .execute(&mut sqlite)
        .await
        .expect("write SQLite fixture");
    fixture
}

#[tokio::test]
async fn waits_for_create_and_import_before_attaching_the_managed_database() {
    let mock = Mock::default();
    let (api, task) = gateway(mock.clone()).await;
    let fixture = snapshot(
        "CREATE TABLE migrations(id INTEGER PRIMARY KEY); INSERT INTO migrations VALUES(5)",
    )
    .await;
    let operations = api
        .migrate(fixture.path(), TARGET, async |stage, id| {
            mock.record(format!("settle {stage:?} {id}"));
            Ok(())
        })
        .await
        .expect("managed conversion");
    task.abort();
    assert_eq!(
        (operations.create, operations.import, operations.attach),
        (CREATE, IMPORT, Some(ATTACH))
    );
    let events = mock.events.lock().expect("read mock events");
    assert_eq!(
        *events,
        [
            "GET /api/v1/database-servers/pg".to_owned(),
            "POST /api/v1/database-connections".to_owned(),
            format!("settle Create {CREATE}"),
            format!("GET /api/v1/operations/{CREATE}"),
            "POST /api/v1/database-connections/new-db/import".to_owned(),
            format!("settle Import {IMPORT}"),
            format!("GET /api/v1/operations/{IMPORT}"),
            "PUT /api/v1/instances/42/database-connections/new-db".to_owned(),
            format!("settle Attach {ATTACH}"),
            format!("GET /api/v1/operations/{ATTACH}"),
        ]
    );
}

#[tokio::test]
async fn stops_on_conversion_or_server_refusal_without_creating_a_database() {
    let mock = Mock {
        wrong_server: true,
        ..Mock::default()
    };
    let (api, task) = gateway(mock.clone()).await;
    let invalid =
        snapshot("CREATE TABLE migrations(id); INSERT INTO migrations VALUES(5), ('oops')").await;
    let error = api
        .migrate(invalid.path(), TARGET, async |_, _| Ok(()))
        .await
        .expect_err("conversion fails");
    assert!(matches!(error, MigrationError::Conversion(_)));
    assert!(mock.events.lock().expect("read mock events").is_empty());

    let valid = snapshot(
        "CREATE TABLE migrations(id INTEGER PRIMARY KEY); INSERT INTO migrations VALUES(5)",
    )
    .await;
    let error = api
        .migrate(valid.path(), TARGET, async |_, _| Ok(()))
        .await
        .expect_err("only a PostgreSQL server is accepted");
    task.abort();
    assert!(matches!(error, MigrationError::Server));
    assert_eq!(
        *mock.events.lock().expect("read mock events"),
        ["GET /api/v1/database-servers/pg"]
    );
}

#[tokio::test]
async fn leaves_instance_untouched_if_the_import_fails() {
    let mock = Mock {
        refuse_import: true,
        ..Mock::default()
    };
    let (api, task) = gateway(mock.clone()).await;
    let fixture = snapshot(
        "CREATE TABLE migrations(id INTEGER PRIMARY KEY); INSERT INTO migrations VALUES(5)",
    )
    .await;
    let error = api
        .migrate(fixture.path(), TARGET, async |_, _| Ok(()))
        .await
        .expect_err("failed import prevents attach");
    task.abort();
    assert!(matches!(
        error,
        MigrationError::Operation(Stage::Import, IMPORT, "failed")
    ));
    assert!(
        !mock
            .events
            .lock()
            .expect("read mock events")
            .iter()
            .any(|event| event.starts_with("PUT"))
    );
}
