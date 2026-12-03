use std::fs::{File, Permissions, read_to_string, set_permissions};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use laravel::db::sqlx::{self, Connection as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

const REQUEST_ID: &str = "11111111-2222-4333-8444-555555555555";
const ALLOW: &str = "/api/v1/nodes/1/firewall-rules/allow";
const QUERY: &str = "/api/v1/database-connections/sample/query";
const IMPORT: &str = "/api/v1/database-connections/sample/import";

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
        let child = Command::new(executable)
            .arg("serve")
            .env_clear()
            .env("DB_DATABASE", database)
            .env("SPIKE_NATIVE_DB", dir.path().join("native.sqlite"))
            .env("ORBIT_RUST_LISTEN_SOCKET", dir.path().join("gateway.sock"))
            .env("ORBIT_RUST_ENGINE_SOCKET", dir.path().join("evidence.sock"))
            .env("ORBIT_RUST_BROADCAST_PROJECTOR", "1")
            .stdout(Stdio::null())
            .stderr(File::create(dir.path().join("gateway.stderr")).unwrap())
            .spawn()
            .unwrap();
        Self { child, dir, db }
    }

    async fn connect(&self) -> UnixStream {
        let socket = self.dir.path().join("gateway.sock");
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(stream) = UnixStream::connect(&socket).await {
                    break stream;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }

    async fn request(&self, path: &str, peer: &str, content_length: usize) -> UnixStream {
        let mut stream = self.connect().await;
        stream
            .write_all(
                format!(
                    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\nX-Orbit-Ingress-Peer: {peer}\r\nX-Orbit-Request-Id: {REQUEST_ID}\r\nConnection: close\r\n\r\n"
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

    // Process creation still rejects an empty/lost multipart body.
    let id = uuid::Uuid::new_v4();
    let mut client = gateway.connect().await;
    client.write_all(format!(
        "POST /api/v1/processes HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: Multipart/Form-Data; boundary=fields\r\nContent-Length: 0\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {id}\r\nConnection: close\r\n\r\n"
    ).as_bytes()).await.unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 422"),
        "POST /api/v1/processes: {reply}"
    );
    let (_, body) = reply.split_once("\r\n\r\n").unwrap();
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["error"]["code"], "validation.failed");
    assert!(body["error"]["details"]["body"].is_array());

    let count: i64 = sqlx::query_scalar("select count(*) from operations")
        .fetch_one(&mut gateway.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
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
async fn process_create_decodes_multipart_form_fields_and_forwards_urlencoded() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1, 'gateway', 'active');
         CREATE TABLE instances (id INTEGER PRIMARY KEY, node_id INTEGER);",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();

    let id = uuid::Uuid::new_v4();
    let multipart = concat!(
        "--orbitfields\r\n",
        "Content-Disposition: form-data; name=\"target_type\"\r\n\r\n",
        "node\r\n",
        "--orbitfields\r\n",
        "Content-Disposition: form-data; name=\"target_id\"\r\n\r\n",
        "1\r\n",
        "--orbitfields\r\n",
        "Content-Disposition: form-data; name=\"name\"\r\n\r\n",
        "worker\r\n",
        "--orbitfields\r\n",
        "Content-Disposition: form-data; name=\"runtime\"\r\n\r\n",
        "systemd\r\n",
        "--orbitfields\r\n",
        "Content-Disposition: form-data; name=\"command[]\"\r\n\r\n",
        "/bin/true\r\n",
        "--orbitfields--\r\n",
    );
    let mut client = gateway.connect().await;
    client.write_all(format!(
        "POST /api/v1/processes HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: multipart/form-data; boundary=orbitfields\r\nContent-Length: {}\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Request-Id: {id}\r\nConnection: close\r\n\r\n{multipart}",
        multipart.len()
    ).as_bytes()).await.unwrap();

    let (mut req_stream, _) = tokio::time::timeout(Duration::from_secs(3), worker.accept())
        .await
        .expect("create handler contacted target qualifier")
        .unwrap();
    let mut worker_req = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), req_stream.read(&mut worker_req))
        .await
        .unwrap()
        .unwrap();
    let raw = String::from_utf8_lossy(&worker_req[..n]);
    assert!(
        raw.starts_with("POST /engine/process/create-target HTTP/1.1"),
        "{raw}"
    );
    let (_, body) = raw.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(payload["content_type"], "application/x-www-form-urlencoded");
    assert_eq!(
        payload["raw_body"],
        "target_type=node&target_id=1&name=worker&runtime=systemd&command%5B%5D=%2Fbin%2Ftrue"
    );

    let refusal =
        r#"{"error":{"code":"process.target_unavailable","message":"stop","details":{}}}"#;
    let _ = req_stream
        .write_all(
            format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{refusal}",
                refusal.len()
            )
            .as_bytes(),
        )
        .await;
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 503"), "{reply}");

    let props: String =
        sqlx::query_scalar("select properties from activity_log where request_id=?")
            .bind(id.to_string())
            .fetch_one(&mut gateway.db)
            .await
            .unwrap();
    let props: serde_json::Value = serde_json::from_str(&props).unwrap();
    assert_eq!(props["input"]["name"], "worker");
    assert_eq!(props["input"]["target_type"], "node");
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
