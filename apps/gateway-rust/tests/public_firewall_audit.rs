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
async fn a_bodyless_delete_with_an_empty_fpm_media_type_reaches_peer_validation() {
    let gateway = Gateway::start().await;
    for content_type in ["", "Content-Type: \r\n"] {
        let mut client = gateway.connect().await;
        let request = format!(
            "DELETE /api/v1/metrics/exporters/1 HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 192.0.2.1\r\n{content_type}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        client.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        assert!(
            response.starts_with("HTTP/1.1 403 ") && response.contains("peer.identity_unknown"),
            "{response}"
        );
    }
}

#[tokio::test]
async fn analytics_and_metrics_refuse_multipart_before_admission() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
         INSERT INTO node_roles VALUES (1,'gateway','active');
         CREATE TABLE instances (id INTEGER, node_id INTEGER, source_layout TEXT, branch_override TEXT);
         INSERT INTO instances VALUES (1,1,'checkout',NULL);
         ALTER TABLE nodes ADD COLUMN architecture TEXT DEFAULT 'x86_64';
         ALTER TABLE nodes ADD COLUMN user TEXT DEFAULT 'orbit';
         ALTER TABLE nodes ADD COLUMN ssh_host_fingerprint TEXT;",
    )
    .execute(&mut gateway.db)
    .await
    .unwrap();

    let mut requests = 0;
    for (method, path) in [
        ("POST", "/api/v1/instances/1/analytics"),
        ("DELETE", "/api/v1/instances/1/analytics"),
        ("POST", "/api/v1/metrics"),
        ("DELETE", "/api/v1/metrics"),
        ("PUT", "/api/v1/metrics/exporters/1"),
        ("DELETE", "/api/v1/metrics/exporters/1"),
    ] {
        for (media, body, length, expected) in [
            ("multipart/form-data; boundary=fixture", "", 0, 422),
            (
                "multipart/form-data; boundary=fixture",
                "--fixture--",
                11,
                422,
            ),
            ("application/json", "", 0, 422),
            ("application/json", "{", 1, 422),
            ("application/json", "", 3 * 1024 * 1024, 413),
        ] {
            let mut client = gateway.connect().await;
            // The common front door checks declared lengths. Chunking exercises the
            // handler's own body read and Activity completion on a streaming rejection.
            let framing = if expected == 413 {
                "Transfer-Encoding: chunked".into()
            } else {
                format!("Content-Length: {length}")
            };
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\n\
                 Content-Type: {media}\r\n{framing}\r\nConnection: close\r\n\r\n{body}"
            );
            client.write_all(request.as_bytes()).await.unwrap();
            let (reader, mut writer) = client.into_split();
            if expected == 413 {
                tokio::spawn(async move {
                    let chunk = [b' '; 65536];
                    for _ in 0..length / chunk.len() {
                        if writer.write_all(b"10000\r\n").await.is_err()
                            || writer.write_all(&chunk).await.is_err()
                            || writer.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                    }
                    let _ = writer.write_all(b"0\r\n\r\n").await;
                });
            }
            let mut status_line = String::new();
            let mut reader = tokio::io::BufReader::new(reader);
            tokio::time::timeout(
                Duration::from_secs(3),
                tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut status_line),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                status_line.starts_with(&format!("HTTP/1.1 {expected} ")),
                "{method} {path} {media} {length}: {status_line}"
            );
            requests += 1;
        }
    }
    // Also refuse a keyed non-empty multipart body (e.g. caller-submitted goals) before replay or admission.
    let body = "--fixture\r\nContent-Disposition: form-data; name=\"goals[0][goal_type]\"\r\n\r\nGoal.Pageview\r\n--fixture--\r\n";
    let mut client = gateway.connect().await;
    let request = format!(
        "POST /api/v1/instances/1/analytics HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\n\
         Idempotency-Key: multipart-goals\r\nContent-Type: MULTIPART/FORM-DATA; boundary=fixture\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 422 "));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(body).unwrap(),
        serde_json::json!({"error": {"code": "validation.failed", "message": "The request data is invalid.", "details": {"body": ["Multipart form data is not supported on this route."]}}})
    );
    requests += 1;
    let counts: (i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM operations), count(*), count(CASE WHEN status='failed' THEN 1 END) FROM activity_log")
        .fetch_one(&mut gateway.db).await.unwrap();
    assert_eq!(counts, (0, requests, requests));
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

#[tokio::test]
async fn analytics_audits_before_receiving_the_body() {
    assert_activity_after_kill("/api/v1/instances/1/analytics", "instance:analytics:enable").await;
}

#[tokio::test]
async fn metrics_fetches_two_nodes_concurrently_within_the_relay_deadline() {
    let mut gateway = Gateway::start().await;
    sqlx::raw_sql(
        "CREATE TABLE node_roles (id INTEGER,node_id INTEGER,role TEXT,status TEXT,failed_step TEXT);
         INSERT INTO node_roles VALUES (1,1,'gateway','active',NULL),(2,2,'app-dev','active',NULL);
         ALTER TABLE nodes ADD COLUMN architecture TEXT DEFAULT 'x86_64';
         ALTER TABLE nodes ADD COLUMN user TEXT DEFAULT 'orbit';
         ALTER TABLE nodes ADD COLUMN ssh_host_fingerprint TEXT DEFAULT 'fixture';
         INSERT INTO nodes (id,name,wireguard_ip,status,platform) VALUES (2,'app','10.44.0.2','active','linux');"
    ).execute(&mut gateway.db).await.unwrap();
    let worker = tokio::net::UnixListener::bind(gateway.dir.path().join("evidence.sock")).unwrap();
    let mut client = gateway.connect().await;
    let cutoff = (std::time::SystemTime::now() + Duration::from_secs(2))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let body = r#"{"node_id":1}"#;
    client.write_all(format!(
        "POST /api/v1/metrics HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Orbit-Ingress-Peer: 127.0.0.1\r\nX-Orbit-Admission-Deadline-Ms: {cutoff}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()
    ).as_bytes()).await.unwrap();
    let mut sockets = Vec::new();
    for _ in 0..2 {
        sockets.push(
            tokio::time::timeout(Duration::from_secs(3), worker.accept())
                .await
                .expect("both requests must arrive before either provider replies")
                .unwrap()
                .0,
        );
    }
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(3), client.read_to_string(&mut response))
        .await
        .expect("refusal at the PHP cutoff")
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.1 503 ") && response.contains("metrics.gateway_unavailable")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM operations")
            .fetch_one(&mut gateway.db)
            .await
            .unwrap(),
        0
    );
}
