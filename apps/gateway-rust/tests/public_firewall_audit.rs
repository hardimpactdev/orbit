use std::fs::{File, Permissions, read_to_string, set_permissions};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use laravel::db::sqlx::{self, Connection as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixDatagram, UnixStream};

const REQUEST_ID: &str = "11111111-2222-4333-8444-555555555555";
const ALLOW: &str = "/api/v1/nodes/1/firewall-rules/allow";
const QUERY: &str = "/api/v1/database-connections/sample/query";
const IMPORT: &str = "/api/v1/database-connections/sample/import";
/// How long a child Gateway may take to boot and bind its listener. Loaded CI runners need
/// well over a second; a healthy child reports ready in milliseconds.
const STARTUP_BUDGET: Duration = Duration::from_secs(60);

struct Gateway {
    child: Child,
    dir: tempfile::TempDir,
    db: sqlx::SqliteConnection,
}

impl Gateway {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        let database = dir.path().join("gateway.sqlite");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(true);
        let mut db = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE operations (id INTEGER PRIMARY KEY, kind TEXT, target_type TEXT, target_id INTEGER,
                status TEXT, sequence INTEGER, current_step TEXT, cancel_requested_at TEXT);
             CREATE TABLE firewall_rules (id INTEGER PRIMARY KEY);
             CREATE TABLE nodes (id INTEGER PRIMARY KEY, name TEXT, wireguard_ip TEXT, status TEXT,
                platform TEXT, public_ssh_port INTEGER);
             INSERT INTO nodes VALUES (1,'caller','127.0.0.1','active','linux',22);
             CREATE TABLE activity_log (id INTEGER PRIMARY KEY, log_name TEXT, description TEXT, event TEXT,
                properties TEXT, request_id TEXT, command TEXT, caller_node_id INTEGER, caller_ip TEXT, status TEXT,
                created_at TEXT, updated_at TEXT, duration_ms INTEGER, error_code TEXT, subject_type TEXT,
                subject_id INTEGER, target_node_id INTEGER);
             CREATE TABLE rust_broadcast_outbox (id INTEGER PRIMARY KEY, event TEXT, channel TEXT, snapshot TEXT);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        let executable = std::env::var_os("NEXTEST_BIN_EXE_orbit-gateway")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_orbit-gateway").into());
        // The listener sends READY=1 here once its socket is bound (firewall_ingress::notify_ready).
        let notify_path = dir.path().join("notify.sock");
        let notify = UnixDatagram::bind(&notify_path).unwrap();
        let child = Command::new(executable)
            .arg("serve")
            .env_clear()
            .env("ORBIT_HOME", dir.path())
            .env("NOTIFY_SOCKET", &notify_path)
            .env("DB_DATABASE", database)
            .env("SPIKE_NATIVE_DB", dir.path().join("native.sqlite"))
            .env("ORBIT_RUST_LISTEN_SOCKET", dir.path().join("gateway.sock"))
            .env("ORBIT_RUST_ENGINE_SOCKET", dir.path().join("evidence.sock"))
            .env("ORBIT_RUST_BROADCAST_PROJECTOR", "1")
            .stdout(Stdio::null())
            .stderr(File::create(dir.path().join("gateway.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut gateway = Self { child, dir, db };
        gateway.wait_until_ready(notify).await;
        gateway
    }

    /// Waits for the child's readiness notice. Fails fast if the child exits, and reports
    /// the child's stderr either way.
    async fn wait_until_ready(&mut self, notify: UnixDatagram) {
        let started = Instant::now();
        let child = &mut self.child;
        let outcome = tokio::time::timeout(STARTUP_BUDGET, async {
            let mut message = [0; 64];
            loop {
                tokio::select! {
                    received = notify.recv(&mut message) => {
                        if message[..received.unwrap()] == *b"READY=1" {
                            return Ok(());
                        }
                    }
                    () = tokio::time::sleep(Duration::from_millis(50)) => {
                        if let Some(status) = child.try_wait().unwrap() {
                            return Err(format!("exited with {status}"));
                        }
                    }
                }
            }
        })
        .await;
        let failure = match outcome {
            Ok(Ok(())) => return,
            Ok(Err(exit)) => exit,
            Err(_) => format!("did not report READY=1 within {STARTUP_BUDGET:?}"),
        };
        let stderr = read_to_string(self.dir.path().join("gateway.stderr")).unwrap_or_default();
        panic!(
            "test Gateway {failure} after {:?}; stderr:\n{stderr}",
            started.elapsed()
        );
    }

    async fn connect(&self) -> UnixStream {
        UnixStream::connect(self.dir.path().join("gateway.sock"))
            .await
            .expect("a ready Gateway accepts connections")
    }

    async fn request(&self, path: &str, peer: &str, content_length: usize) -> UnixStream {
        self.request_method("POST", path, peer, content_length)
            .await
    }

    async fn request_method(
        &self,
        method: &str,
        path: &str,
        peer: &str,
        content_length: usize,
    ) -> UnixStream {
        let mut stream = self.connect().await;
        stream
            .write_all(
                format!(
                    "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nX-Orbit-Ingress-Peer: {peer}\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        stream
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    async fn notices(&mut self) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT event, json_extract(snapshot, '$[3]') FROM rust_broadcast_outbox ORDER BY id",
        )
        .fetch_all(&mut self.db)
        .await
        .unwrap()
    }
}

async fn database_validation(method: &str, path: &str, body: &[u8], details: serde_json::Value) {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');
         CREATE TABLE database_servers (id INTEGER PRIMARY KEY, slug TEXT);",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let mut stream = gateway
        .request_method(method, path, "127.0.0.1", body.len())
        .await;
    stream.write_all(body).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 422 "), "{response}");
    let response: serde_json::Value = serde_json::from_str(body).unwrap();
    let names = |fields: &serde_json::Value| {
        fields
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&response["error"]["details"]), names(&details));
    assert_eq!(
        response,
        serde_json::json!({"error":{
            "code":"validation.failed", "message":"The request data is invalid.", "details":details
        }})
    );
}

#[tokio::test]
async fn empty_database_registration_reports_slug_and_driver() {
    database_validation(
        "POST",
        "/api/v1/database-connections",
        b"{}",
        serde_json::json!({
            "slug":["The slug field is required."], "driver":["The driver field is required."]
        }),
    )
    .await;
}

#[tokio::test]
async fn database_registration_collects_malformed_fields() {
    database_validation(
        "POST",
        "/api/v1/database-connections",
        br#"{"port":0,"driver":"bad","slug":"INVALID"}"#,
        serde_json::json!({
            "slug":["The slug field format is invalid."],
            "driver":["The selected driver is invalid."],
            "port":["The port field must be at least 1."]
        }),
    )
    .await;
}

#[tokio::test]
async fn empty_database_server_create_reports_slug_and_node() {
    database_validation(
        "POST",
        "/api/v1/database-servers",
        b"{}",
        serde_json::json!({
            "slug":["The slug field is required."], "node_id":["The node id field is required."]
        }),
    )
    .await;
}

#[tokio::test]
async fn database_server_create_reports_invalid_slug_before_missing_node() {
    database_validation("POST", "/api/v1/database-servers", br#"{"slug":"BAD"}"#, serde_json::json!({
        "slug":["The slug field format is invalid."], "node_id":["The node id field is required."]
    })).await;
}

#[tokio::test]
async fn invalid_database_server_update_precedes_missing_server() {
    database_validation(
        "PATCH",
        "/api/v1/database-servers/missing",
        br#"{"require_password":false}"#,
        serde_json::json!({
            "require_password":["The require_password field must be true."]
        }),
    )
    .await;
}

#[tokio::test]
async fn control_rejects_multipart_even_when_php_has_consumed_the_body() {
    let mut gateway = Gateway::start().await;
    let schedule = "/api/v1/schedules/55555555-5555-4555-8555-555555555555";
    for (method, path) in [
        ("POST", "/api/v1/schedules".to_owned()),
        ("POST", format!("{schedule}/activate")),
        ("POST", format!("{schedule}/disable")),
        ("POST", format!("{schedule}/run")),
        ("DELETE", schedule.to_owned()),
        ("POST", "/api/v1/processes".to_owned()),
        ("PATCH", "/api/v1/processes/4".to_owned()),
        ("POST", "/api/v1/processes/4/stop".to_owned()),
        (
            "POST",
            "/api/v1/processes/4/upgrade?version=latest".to_owned(),
        ),
        ("DELETE", "/api/v1/processes/4?instance=1".to_owned()),
    ] {
        for body in [
            "",
            "--fields\r\nContent-Disposition: form-data; name=\"instance\"\r\n\r\n4\r\n--fields--\r\n",
        ] {
            let id = uuid::Uuid::new_v4();
            let mut client = gateway.connect().await;
            client.write_all(format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: Multipart/Form-Data; boundary=fields\r\nContent-Length: {}\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {id}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
            let mut reply = String::new();
            client.read_to_string(&mut reply).await.unwrap();
            assert!(
                reply.starts_with("HTTP/1.1 422"),
                "{method} {path}: {reply}"
            );
            let (_, body) = reply.split_once("\r\n\r\n").unwrap();
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["error"]["code"], "validation.failed");
            assert!(body["error"]["details"]["body"].is_array());
            let count: i64 = sqlx::query_scalar("select count(*) from activity_log where request_id=? and error_code='validation.failed'")
                .bind(id.to_string()).fetch_one(&mut gateway.db).await.unwrap();
            assert_eq!(count, 1, "{method} {path}");
        }
    }
    let count: i64 = sqlx::query_scalar("select count(*) from operations")
        .fetch_one(&mut gateway.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn keyless_control_listener_returns_php_receipts_and_records_the_owner() {
    use serde_json::json;
    use sha2::{Digest, Sha256};

    let mut gateway = Gateway::start().await;
    let schedule = "55555555-5555-4555-8555-555555555555";
    sqlx::raw_sql(r"
        create table processes (id integer primary key,owner_type text,owner_id integer);
        create table instances (id integer primary key,node_id integer,source_layout text,branch_override text);
        create table schedules (id text primary key,target_type text,target_id integer,name text);
        create table node_roles (node_id integer, role text,status text);
        create table operation_idempotency_aliases (operation_id integer,kind text,key text,fingerprint text);
        insert into node_roles values (1,'gateway','active');
        insert into instances values (9,1,'checkout','feature/override');
        insert into processes values (4,'instance',9);
        insert into schedules values ('55555555-5555-4555-8555-555555555555','instance',9,'daily');
        alter table operations add column idempotency_key text;
        alter table operations add column idempotency_fingerprint text;
        alter table operations add column input text;
        alter table operations add column node_id integer;
        alter table operations add column state text;
        alter table operations add column result text;
        alter table operations add column failed_step text;
        alter table operations add column error_code text;
        alter table operations add column attempts integer default 1;
        alter table operations add column triggered_by text;
        alter table operations add column started_at text;
        alter table operations add column finished_at text;
        alter table operations add column created_at text;
    ").execute(&mut gateway.db).await.unwrap();
    for (kind, method, path, target) in [
        ("process.create", "POST", "processes".into(), json!([])),
        (
            "process.update",
            "PATCH",
            "processes/4".into(),
            json!({"process":4}),
        ),
        (
            "process.stop",
            "POST",
            "processes/4/stop".into(),
            json!({"process":4}),
        ),
        (
            "process.upgrade",
            "POST",
            "processes/4/upgrade".into(),
            json!({"process":4}),
        ),
        (
            "process.destroy",
            "DELETE",
            "processes/4".into(),
            json!({"process":"4"}),
        ),
        ("schedule.create", "POST", "schedules".into(), json!([])),
        (
            "schedule.enable",
            "POST",
            format!("schedules/{schedule}/activate"),
            json!({"schedule":schedule}),
        ),
        (
            "schedule.disable",
            "POST",
            format!("schedules/{schedule}/disable"),
            json!({"schedule":schedule}),
        ),
        (
            "schedule.run",
            "POST",
            format!("schedules/{schedule}/run"),
            json!({"schedule":schedule}),
        ),
        (
            "schedule.destroy",
            "DELETE",
            format!("schedules/{schedule}"),
            json!({"schedule":schedule}),
        ),
    ] {
        let body = if kind == "schedule.create" {
            r#"{"name":"daily","target_id":9,"target_type":"instance"}"#
        } else if kind.ends_with(".create") {
            r#"{"target_id":9,"target_type":"instance"}"#
        } else {
            "{}"
        };
        // PHP puts target first and JSON-encodes the canonical request body as a string.
        let fingerprint = hex::encode(Sha256::digest(format!(
            r#"{{"target":{target},"input":{}}}"#,
            json!(body)
        )));
        let id = sqlx::query_scalar::<_,i64>(
            "insert into operations (kind,target_type,target_id,node_id,input,status,sequence,idempotency_key,idempotency_fingerprint)
             values (?,'instance',9,1,'{}','succeeded',1,?,?) returning id")
            .bind(kind).bind(kind).bind(fingerprint).fetch_one(&mut gateway.db).await.unwrap();
        let request_id = uuid::Uuid::new_v4();
        let mut client = gateway.connect().await;
        client.write_all(format!(
            "{method} /api/v1/{path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nIdempotency-Key: {kind}\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {request_id}\r\nConnection: close\r\n\r\n{body}",body.len()
        ).as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 202"), "{kind}: {response}");
        let receipt: serde_json::Value =
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(receipt["data"]["id"], id);
        let subject: (Option<String>,Option<i64>,Option<i64>) = sqlx::query_as(
            "select subject_type,subject_id,target_node_id from activity_log where request_id=? and status='succeeded'"
        ).bind(request_id.to_string()).fetch_one(&mut gateway.db).await.unwrap();
        // PHP binds destroy's string parameter in the controller, after replay middleware.
        let expected = if kind.ends_with(".destroy") {
            (None, None, None)
        } else {
            (Some("instance".into()), Some(9), Some(1))
        };
        assert_eq!(subject, expected, "{kind}");
        let properties: String =
            sqlx::query_scalar("select properties from activity_log where request_id=?")
                .bind(request_id.to_string())
                .fetch_one(&mut gateway.db)
                .await
                .unwrap();
        let properties: serde_json::Value = serde_json::from_str(&properties).unwrap();
        if expected.0.is_some() {
            assert_eq!(properties["source_layout"], "checkout", "{kind}");
            assert_eq!(properties["branch_override"], "feature/override", "{kind}");
        } else {
            assert!(properties.get("source_layout").is_none(), "{kind}");
            assert!(properties.get("branch_override").is_none(), "{kind}");
        }
        if kind.starts_with("schedule.") && expected.0.is_some() {
            assert_eq!(
                properties["schedule"],
                json!({"id":schedule,"target_type":"instance","target_id":9}),
                "{kind}"
            );
        } else {
            assert!(properties.get("schedule").is_none(), "{kind}");
        }
    }
}

#[tokio::test]
async fn create_checks_the_node_returned_by_the_private_qualifier() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "create table node_roles (node_id integer, role text,status text);
         create table settings (value text,scope_type text,scope_id integer,key text,is_secret integer);
         create table node_access (consumer_node_id integer, serving_node_id integer);
         insert into nodes values (2,'qualified','127.0.0.2','active','linux',22);"
    ).execute(&mut gateway.db).await.unwrap();
    let reply = serde_json::json!({
        "created":true,"node_id":2,"workflow":"operation-process-control","budget_seconds":60,
        "process_attributes":{"owner_type":"App\\Models\\Node","owner_id":2,"name":"fixture",
            "runtime":"systemd","runtime_config":{},"restart_policy":"never","desired_state":"stopped",
            "keep_alive":false,"restart_on_deploy":false},
        "operation_input":{},"rust_lifecycle":false
    });
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let app = laravel::axum::Router::new().route(
        "/engine/process/create-target",
        laravel::axum::routing::post(async move || laravel::axum::Json(reply)),
    );
    tokio::spawn(async move { laravel::axum::serve(worker, app).await.unwrap() });
    let mut client = gateway.request("/api/v1/processes", "127.0.0.1", 2).await;
    client.write_all(b"{}").await.unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    let body: serde_json::Value =
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["error"]["code"], "node_access.required");
    assert_eq!(body["error"]["details"]["serving_node"]["id"], 2);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn refused_control_create_records_the_requested_instance_and_its_node() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "create table instances(id integer primary key,node_id integer,source_layout text,branch_override text);
                   insert into instances values (9,1,'worktree',null);",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let body = br#"{"target_type":"instance","target_id":9}"#;
    for family in ["processes", "schedules"] {
        let path = format!("/api/v1/{family}");
        let mut client = gateway.request(&path, "127.0.0.2", body.len()).await;
        client.write_all(body).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 403"));
        let (subject, id, node, properties): (String, i64, i64, String) = sqlx::query_as(
            "select subject_type, subject_id, target_node_id, properties from activity_log
             where status='failed' order by id desc limit 1",
        )
        .fetch_one(&mut gateway.db)
        .await
        .unwrap();
        assert_eq!((subject.as_str(), id, node), ("instance", 9, 1), "{family}");
        let properties: serde_json::Value = serde_json::from_str(&properties).unwrap();
        assert_eq!(properties["source_layout"], "worktree", "{family}");
        assert_eq!(
            properties.get("branch_override"),
            Some(&serde_json::Value::Null),
            "{family}"
        );
    }
}

#[tokio::test]
async fn process_qualifiers_receive_the_query_alongside_the_original_body() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        r"
        create table processes (id integer primary key,owner_type text,owner_id integer);
        create table instances (id integer primary key,node_id integer);
        create table node_roles (node_id integer, role text,status text);
        insert into processes values (4,'App\Models\Node',1);
        insert into node_roles values (1,'gateway','active');
    ",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    use laravel::axum::{Json, Router, http::StatusCode, routing::post};
    let echo = post(async |Json(envelope): Json<serde_json::Value>| {
        (StatusCode::UNPROCESSABLE_ENTITY, Json(envelope))
    });
    let app = Router::new()
        .route("/engine/process/create-target", echo.clone())
        .route("/engine/process/update-target", echo);
    tokio::spawn(async move { laravel::axum::serve(worker, app).await.unwrap() });
    let _ = rustls::crypto::ring::default_provider().install_default();
    let query = "runtime=docker&command%5B%5D=first+argument";
    let body = r#"{"runtime":"systemd"}"#;
    let client = reqwest::Client::builder()
        .unix_socket(gateway.dir.path().join("gateway.sock"))
        .no_proxy()
        .build()
        .unwrap();
    // Wait for the socket before starting the private endpoint.
    drop(gateway.connect().await);
    for (method, path) in [
        (reqwest::Method::POST, "processes"),
        (reqwest::Method::PATCH, "processes/4"),
    ] {
        let reply = client
            .request(method, format!("http://127.0.0.1/api/v1/{path}?{query}"))
            .header("X-Orbit-Ingress-Peer", "127.0.0.1")
            .header("Content-Type", "application/json")
            .body(body)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), 422);
        let envelope: serde_json::Value = reply.json().await.unwrap();
        assert_eq!(envelope["query_string"], query);
        assert_eq!(envelope["raw_body"], body);
    }
}

#[tokio::test]
async fn process_update_forwards_query_string_to_target_qualifier() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1, 'gateway', 'active');
         CREATE TABLE instances (id INTEGER PRIMARY KEY, node_id INTEGER);
         CREATE TABLE processes (id INTEGER PRIMARY KEY, owner_type TEXT, owner_id INTEGER, name TEXT);
         INSERT INTO processes VALUES (4, 'App\\Models\\Node', 1, 'worker');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();

    let id = uuid::Uuid::new_v4();
    let mut client = gateway.connect().await;
    client.write_all(format!(
        "PATCH /api/v1/processes/4?keep_alive=0&restart_policy=always HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 2\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {id}\r\nConnection: close\r\n\r\n{{}}"
    ).as_bytes()).await.unwrap();

    let (mut req_stream, _) = tokio::time::timeout(Duration::from_secs(3), worker.accept())
        .await
        .expect("update handler contacted target qualifier")
        .unwrap();
    let mut worker_req = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), req_stream.read(&mut worker_req))
        .await
        .unwrap()
        .unwrap();
    let raw = String::from_utf8_lossy(&worker_req[..n]);
    assert!(
        raw.starts_with("POST /engine/process/update-target HTTP/1.1"),
        "{raw}"
    );
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(payload["process_id"], 4);
    assert_eq!(
        payload["query_string"],
        "keep_alive=0&restart_policy=always"
    );

    let refusal = r#"{"error":{"code":"validation.failed","message":"The request data is invalid.","details":{"keep_alive":["invalid"]}}}"#;
    let _ = req_stream
        .write_all(
            format!(
                "HTTP/1.1 422 Unprocessable Entity\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}",
                refusal.len()
            )
            .as_bytes(),
        )
        .await;
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 422"), "{reply}");
}

#[tokio::test]
async fn schedule_create_validates_the_body_and_reads_timeout_from_laravel_input() {
    use laravel::axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::{Value, json};
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "create table node_roles (node_id integer, role text,status text);
        insert into node_roles values (1,'gateway','active');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let app = Router::new().route(
        "/engine/schedule/create-target",
        post(async |Json(query): Json<Value>| {
            (
                StatusCode::CONFLICT,
                Json(json!({"timeout":query["timeout_seconds"],"start":query["start"],"name":query["name"]})),
            )
        }),
    );
    tokio::spawn(async move { laravel::axum::serve(worker, app).await.unwrap() });
    let base = json!({"target_type":"node","target_id":1,"name":"daily","calendar":"daily","command":"date"});
    for (body_timeout, expected) in [(None, 60), (Some(90), 90)] {
        let mut body = base.clone();
        if let Some(timeout) = body_timeout {
            body["timeout_seconds"] = json!(timeout);
        }
        let bytes = body.to_string();
        let mut client = gateway
            .request(
                "/api/v1/schedules?timeout_seconds=60&start=0",
                "127.0.0.1",
                bytes.len(),
            )
            .await;
        client.write_all(bytes.as_bytes()).await.unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 409"), "{reply}");
        let echoed: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(
            echoed,
            json!({"timeout":expected,"start":true,"name":"daily"})
        );
    }
    let bytes = base.to_string();
    let mut client = gateway.connect().await;
    client.write_all(format!(
        "POST /api/v1/schedules?target_type=node&target_id=1&name=from-query&calendar=daily&command=date&timeout_seconds=1e2 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nConnection: close\r\n\r\n{bytes}",bytes.len()
    ).as_bytes()).await.unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 409"), "{reply}");
    let echoed: Value = serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        echoed,
        json!({"timeout":100,"start":true,"name":"from-query"})
    );
}

#[tokio::test]
async fn process_destroy_uses_one_relay_deadline_for_both_worker_calls() {
    use laravel::axum::{Json, Router, routing::post};
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        r"create table processes (id integer primary key,owner_type text,owner_id integer);
        create table instances (id integer primary key,node_id integer);
        create table node_roles (node_id integer, role text,status text);
        insert into processes values (4,'App\Models\Node',1);
        insert into node_roles values (1,'gateway','active');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let (observed, mut calls) = tokio::sync::mpsc::channel(1);
    let app = Router::new()
        .route(
            "/engine/process/removal-guard",
            post(async || {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Json(serde_json::json!({"allowed":true}))
            }),
        )
        .route(
            "/engine/process/destroy-target",
            post(async move || {
                observed.send(()).await.unwrap();
                std::future::pending::<()>().await
            }),
        );
    tokio::spawn(async move { laravel::axum::serve(worker, app).await.unwrap() });
    let mut client = gateway.connect().await;
    let cutoff = (std::time::SystemTime::now() + Duration::from_secs(2))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    client.write_all(format!("DELETE /api/v1/processes/4 HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Destroy-Deadline-Ms: {cutoff}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), calls.recv())
        .await
        .unwrap()
        .unwrap();
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut reply))
        .await
        .expect("destroy qualification outlived the caller")
        .unwrap();
    assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");
    assert!(reply.contains("process.target_unavailable"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn process_upgrade_refuses_late_qualification_before_admission() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        r"
        create table processes (id integer primary key,owner_type text,owner_id integer);
        create table instances (id integer primary key,node_id integer);
        create table node_roles (node_id integer, role text,status text);
        insert into processes values (4,'App\Models\Node',1);
        insert into node_roles values (1,'gateway','active');
    ",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let mut client = gateway.connect().await;
    let cutoff = (std::time::SystemTime::now() + Duration::from_secs(1))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let body = r#"{"version":"v1.2.3"}"#;
    client.write_all(format!("POST /api/v1/processes/4/upgrade HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Upgrade-Deadline-Ms: {cutoff}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    let (_pending, _) = tokio::time::timeout(Duration::from_secs(3), worker.accept())
        .await
        .unwrap()
        .unwrap();
    let mut answer = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut answer))
        .await
        .expect("relay cutoff must bound qualification")
        .unwrap();
    assert!(answer.starts_with("HTTP/1.1 503"), "{answer}");
    assert!(answer.contains("process.target_unavailable"));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn late_project_merge_evidence_cannot_admit_an_operation() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');
         CREATE TABLE projects (id INTEGER, repository_url TEXT, default_branch TEXT,
            merge_check TEXT, review_and_merge INTEGER, source_access TEXT);
         INSERT INTO projects VALUES (7,'https://github.com/acme/demo','main','CI',1,'github_app');
         CREATE TABLE tasks (id INTEGER, parent_id INTEGER, project_id INTEGER, watched_pr_number INTEGER,
            watched_pr_completion TEXT, status TEXT);
         ALTER TABLE operations ADD COLUMN input TEXT;
         ALTER TABLE operations ADD COLUMN result TEXT;
         ALTER TABLE operations ADD COLUMN idempotency_key TEXT;
         ALTER TABLE operations ADD COLUMN idempotency_fingerprint TEXT;
         CREATE TABLE operation_idempotency_aliases (operation_id INTEGER, kind TEXT, key TEXT, fingerprint TEXT);",
    ).execute(&mut gateway.db).await.unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let mut client = gateway.connect().await;
    let cutoff = (std::time::SystemTime::now() + Duration::from_secs(1))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let body = serde_json::json!({"pull_request": 42, "head_sha": "b".repeat(40)}).to_string();
    client.write_all(format!(
        "POST /api/v1/projects/7/pr-merge HTTP/1.1\r\nHost: 127.0.0.1\r\nAccept: application/json\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\n\
        X-Orbit-Merge-Deadline-Ms: {cutoff}\r\nIdempotency-Key: slow-evidence\r\nContent-Type: application/json\r\n\
        Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
    ).as_bytes()).await.unwrap();
    let (mut evidence, _) = tokio::time::timeout(Duration::from_secs(3), worker.accept())
        .await
        .expect("handler requested GitHub evidence")
        .unwrap();

    // Hold back success until the caller has actually received its refusal.
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .expect("admission returned while evidence was pending")
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 503"));
    assert!(response.contains("project.gateway_unavailable"));
    let body = r#"{"repository":"acme/demo","base_ref":"main","head_ref":"feature","check":"CI"}"#;
    let _ = evidence
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn firewall_mutations_refuse_an_empty_cidr_prefix() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let input = br#"{"port":"8443","source":"10.0.0.1/"}"#;
    for action in ["allow", "deny", "remove"] {
        let path = format!("/api/v1/nodes/1/firewall-rules/{action}");
        let mut stream = gateway.request(&path, "127.0.0.1", input.len()).await;
        stream.write_all(input).await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();

        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 422 "), "{action}: {response}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(body).unwrap(),
            serde_json::json!({"error": {
                "code": "validation.failed",
                "message": "The request data is invalid.",
                "details": {"source": ["The source must be any or a valid IPv4 or IPv6 CIDR."]}
            }}),
            "{action}"
        );
    }
}

#[tokio::test]
async fn listener_reports_one_redacted_internal_error_without_changing_the_response() {
    assert_internal_failure(
        ALLOW,
        "/api/v1/nodes/{node}/firewall-rules/allow",
        r#"{"password":"[REDACTED]"}"#,
    )
    .await;
}

#[tokio::test]
async fn database_query_and_import_report_one_redacted_internal_error() {
    assert_internal_failure(
        QUERY,
        "/api/v1/database-connections/{database_connection}/query",
        "[]",
    )
    .await;
    assert_internal_failure(
        IMPORT,
        "/api/v1/database-connections/{database_connection}/import",
        r#"{"password":"[REDACTED]"}"#,
    )
    .await;
}

async fn assert_internal_failure(path: &str, route: &str, expected_input: &str) {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        r#"CREATE VIEW node_roles AS
            SELECT node_id, role, status FROM "fixture private database identifier";
           CREATE VIEW database_connections AS
            SELECT id, slug FROM "fixture private database identifier";"#,
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let input: &[u8] = if path == QUERY {
        br#"{"sql":"fixture private request body"}"#
    } else {
        br#"{"password":"fixture private request body"}"#
    };
    let mut stream = gateway.request(path, "127.0.0.1", input.len()).await;
    stream.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();

    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 500 "));
    assert!(headers.contains(&format!("x-orbit-request-id: {REQUEST_ID}\r\n")));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({"error": {
            "code": "gateway.unhandled",
            "message": "The gateway could not complete the request.",
            "details": {}
        }})
    );
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT request_id, status, error_code, properties FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    let [(request_id, status, code, properties)] = rows.as_slice() else {
        panic!("expected one Activity, got {}", rows.len());
    };
    assert_eq!(request_id, REQUEST_ID);
    assert_eq!(status, "failed");
    assert_eq!(code, "gateway.unhandled");
    let properties: serde_json::Value = serde_json::from_str(properties).unwrap();
    assert_eq!(
        properties["input"],
        serde_json::from_str::<serde_json::Value>(expected_input).unwrap()
    );

    let journal = read_to_string(gateway.dir.path().join("gateway.stderr")).unwrap();
    for private in [
        "fixture private",
        "select null as value from node_roles",
        "select id from database_connections",
    ] {
        assert!(!journal.contains(private));
    }
    let [line]: [&str; 1] = journal.lines().collect::<Vec<_>>().try_into().unwrap();
    let record: serde_json::Value =
        serde_json::from_str(line.strip_prefix("<3>").unwrap()).unwrap();
    assert_eq!(record["level"], "error");
    assert_eq!(record["runtime"], "rust");
    assert_eq!(record["request_id"], REQUEST_ID);
    assert_eq!(record["route"], route);
    assert_eq!(record["status"], 500);
    assert_eq!(record["code"], "gateway.unhandled");
    let chain = record["error_chain"].as_array().unwrap();
    assert!(
        chain.iter().any(|cause| cause["type"] == "database"
            && cause["code"] == 1
            && cause["reason"] == "no such table"),
        "{record}"
    );
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test]
async fn listener_killed_while_reading_the_body_leaves_one_running_activity_and_no_admission() {
    assert_activity_after_kill(ALLOW, "firewall:allow").await;
}

#[tokio::test]
async fn database_query_and_import_start_audit_before_reading_the_body() {
    assert_activity_after_kill(QUERY, "database:query").await;
    assert_activity_after_kill(IMPORT, "database:import").await;
}

async fn assert_activity_after_kill(path: &str, command: &str) {
    let mut gateway = Gateway::start().await;
    let _stream = gateway.request(path, "127.0.0.1", 20).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM activity_log")
                .fetch_one(&mut gateway.db)
                .await
                .unwrap();
            if count > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    gateway.stop();

    let rows: Vec<(String, String, i64, String, String)> =
        sqlx::query_as("SELECT request_id, status, caller_node_id, command, json_extract(properties, '$.input') FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [(
            REQUEST_ID.into(),
            "running".into(),
            1,
            command.into(),
            "[]".into()
        )]
    );
    assert_eq!(
        gateway.notices().await,
        [("activity.created".into(), "running".into())]
    );
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM operations), (SELECT count(*) FROM firewall_rules)",
    )
    .fetch_one(&mut gateway.db)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
}

#[tokio::test]
async fn listener_finishes_the_same_activity_with_sanitized_input_and_an_ordered_update() {
    let mut gateway = Gateway::start().await;
    let input = br#"{"port":"9001","password":"sensitive fixture value"}"#;
    let mut stream = gateway.request(ALLOW, "127.0.0.2", input.len()).await;
    stream.write_all(input).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 403"));
    assert!(response.contains(REQUEST_ID));

    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT request_id, status, error_code, properties FROM activity_log")
            .fetch_all(&mut gateway.db)
            .await
            .unwrap();
    let [(request_id, status, code, properties)] = rows.as_slice() else {
        panic!("expected one Activity, got {}", rows.len());
    };
    assert_eq!(request_id, REQUEST_ID);
    assert_eq!(status, "failed");
    assert_eq!(code, "peer.identity_unknown");
    let properties: serde_json::Value = serde_json::from_str(properties).unwrap();
    assert_eq!(properties["input"]["port"], "9001");
    assert_eq!(properties["input"]["password"], "[REDACTED]");
    assert_eq!(
        gateway.notices().await,
        [
            ("activity.created".into(), "running".into()),
            ("activity.updated".into(), "failed".into()),
        ]
    );
}
