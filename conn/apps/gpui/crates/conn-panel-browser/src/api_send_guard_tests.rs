//! The `/api/send` refusals: the list against the Hub's route inventory, every spelling and
//! method, the Hub by name, address and routing header, and the bridge end to end against local
//! fixtures that count what reaches them.

use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::*;
use crate::web_bridge::{CAPABILITY_API_SEND, WebBridge, WebBridgeConfig};

/// Synthetic credentials the desktop or the Hub holds. None may reach a page.
const HUB_HELD_SESSION: &str = "synthetic-hub-held-session-4f1c0e";
const STATION_BEARER: &str = "synthetic-station-bearer-9d2e7a";
const GITHUB_TOKEN: &str = "ghs_synthetic0000github0000token";
const VAULT_TOKEN: &str = "synthetic-vault-token-77aa31";
const SECRETS: [&str; 4] = [HUB_HELD_SESSION, STATION_BEARER, GITHUB_TOKEN, VAULT_TOKEN];

/// Every listed endpoint by its documented method and path, so each one is named here.
const NAMED: [(&str, &str, &str); 16] = [
    (
        "conn-environment-session",
        "GET",
        "/api/v1/conn/environments/{environment}/session",
    ),
    ("github-token", "GET", "/api/v1/github/token"),
    ("github-app-register", "GET", "/api/v1/github/app/register"),
    ("github-app-callback", "GET", "/api/v1/github/app/callback"),
    (
        "github-app-webhook-set",
        "PUT",
        "/api/v1/github/app/webhook",
    ),
    ("github-app-oauth-set", "PUT", "/api/v1/github/app/oauth"),
    ("github-oauth-start", "POST", "/api/v1/github/oauth/start"),
    (
        "github-oauth-callback",
        "GET",
        "/api/v1/github/oauth/callback",
    ),
    ("github-oauth-disconnect", "DELETE", "/api/v1/github/oauth"),
    (
        "github-personal-auth-set",
        "PUT",
        "/api/v1/github/personal-auth",
    ),
    (
        "node-credentials",
        "POST",
        "/api/v1/nodes/{node}/credentials",
    ),
    ("node-self-enroll", "POST", "/api/v1/nodes/whoami/enroll"),
    ("metrics-credentials", "GET", "/api/v1/metrics/credentials"),
    ("realtime-auth", "POST", "/api/v1/realtime/auth"),
    (
        "route-cache-token",
        "GET",
        "/api/v1/routes/{route}/cache/token",
    ),
    (
        "remote-control-token",
        "POST",
        "/api/v1/instances/{instance}/remote-control/token",
    ),
];

/// Specific non-credential signals the Hub's secret heuristic flags, scoped to the exact field
/// name and JSON schema type (or `no-store` marker) rather than exempting an entire operation.
/// Adding a real secret field beside an exempted boolean or changing its type still fails CI.
/// Also parsed by `contracts/test_gateway_inventory.py` so OpenAPI edits fail fast on Linux.
const NOT_A_CREDENTIAL_SIGNALS: [(&str, &str, &str, &str); 2] = [
    (
        "metrics-task-insights",
        "no-store",
        "",
        "a Prometheus scrape sent with Cache-Control: no-store; it has no credential field",
    ),
    (
        "gateway-release-storage-show",
        "field:credentials_configured",
        "boolean",
        "returns only a credentials_configured boolean; credential values are never returned",
    ),
];

const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../../..")
}

fn read_json(relative: &str) -> Value {
    let path = repo_root().join(relative);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {relative}: {error}"))
}

/// `/api/v1/nodes/{node}` with each parameter as a concrete value.
fn concrete(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            if segment.starts_with('{') {
                "env-7"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn schema_type_tag(schema: &Value) -> String {
    match &schema["type"] {
        Value::String(kind) => kind.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        _ => String::new(),
    }
}

/// The Hub's own rule for an answer that exposes a secret (`exposes_secret` in
/// `crates/gateway/src/api/realtime.rs`), applied to an OpenAPI response and returning every
/// flagged `(signal, schema_type)` pair so exemptions apply only to exact reviewed signals.
fn secret_signals(
    openapi: &Value,
    response: &Value,
    seen: &mut HashSet<String>,
    out: &mut BTreeSet<(String, String)>,
) {
    match response {
        Value::Object(object) => {
            if let Some(reference) = response["$ref"].as_str()
                && seen.insert(reference.to_owned())
            {
                let target = reference
                    .strip_prefix('#')
                    .and_then(|pointer| openapi.pointer(pointer))
                    .unwrap_or_else(|| panic!("unresolved reference {reference}"));
                secret_signals(openapi, target, seen, out);
            }
            for key in ["properties", "headers"] {
                if let Some(fields) = response[key].as_object() {
                    for (raw_name, schema) in fields {
                        let name = raw_name.to_ascii_lowercase();
                        let integer = schema["type"] == "integer"
                            || schema["type"] == json!(["integer", "null"]);
                        if integer
                            && matches!(
                                name.as_str(),
                                "tokens"
                                    | "tokens_per_merged_pr"
                                    | "inputtokens"
                                    | "cachedinputtokens"
                                    | "cachecreationtokens"
                                    | "outputtokens"
                                    | "reasoningtokens"
                                    | "otherinputtokens"
                                    | "otheroutputtokens"
                            )
                        {
                            continue;
                        }
                        if !matches!(
                            name.as_str(),
                            "has_password" | "credential_generation" | "token_type"
                        ) && ["token", "secret", "password", "credential"]
                            .iter()
                            .any(|word| name.contains(word))
                        {
                            out.insert((format!("field:{name}"), schema_type_tag(schema)));
                        }
                    }
                }
            }
            for child in object.values() {
                secret_signals(openapi, child, seen, out);
            }
        }
        Value::Array(values) => {
            for child in values {
                secret_signals(openapi, child, seen, out);
            }
        }
        Value::String(value) if value.to_ascii_lowercase().contains("no-store") => {
            out.insert(("no-store".to_owned(), String::new()));
        }
        _ => {}
    }
}

/// `(operationId, METHOD, path)` of every Hub operation `docs/openapi.json` documents.
fn hub_operations(openapi: &Value) -> Vec<(String, String, String, Value)> {
    let mut operations = Vec::new();
    for (path, item) in openapi["paths"].as_object().expect("paths") {
        for method in ["get", "post", "put", "patch", "delete"] {
            if let Some(operation) = item.get(method) {
                operations.push((
                    operation["operationId"].as_str().expect("id").to_owned(),
                    method.to_ascii_uppercase(),
                    path.clone(),
                    operation.clone(),
                ));
            }
        }
    }
    operations
}

#[test]
fn each_listed_endpoint_is_named_and_refused_at_its_documented_path() {
    assert_eq!(
        HUB_CREDENTIAL_ENDPOINTS.len(),
        NAMED.len(),
        "one name per entry"
    );
    for (operation, method, path) in NAMED {
        let entry = HUB_CREDENTIAL_ENDPOINTS
            .iter()
            .find(|entry| entry.operation == operation)
            .unwrap_or_else(|| panic!("{operation} is listed"));
        assert_eq!(entry.method, method, "{operation}");
        assert_eq!(
            hub_credential_endpoint(&concrete(path)).map(|entry| entry.operation),
            Some(operation),
            "{path}"
        );
    }
}

/// The list is exactly the Hub's answers that can carry a credential, under the Hub's own rule,
/// in the document `contracts/gateway-inventory` checks against the Hub's route table.
#[test]
fn the_list_is_every_hub_answer_that_can_carry_a_credential() {
    let openapi = read_json("docs/openapi.json");
    let operations = hub_operations(&openapi);
    let mut all_signals: std::collections::BTreeMap<String, BTreeSet<(String, String)>> =
        std::collections::BTreeMap::new();
    let mut flagged = BTreeSet::new();
    for (operation, method, path, definition) in &operations {
        let mut signals = BTreeSet::new();
        secret_signals(
            &openapi,
            &definition["responses"],
            &mut HashSet::new(),
            &mut signals,
        );
        if signals.is_empty() {
            continue;
        }
        let unexempted: Vec<_> = signals
            .iter()
            .filter(|(sig, kind)| {
                !NOT_A_CREDENTIAL_SIGNALS
                    .iter()
                    .any(|(id, ex_sig, ex_kind, _)| {
                        *id == operation && *ex_sig == sig && *ex_kind == kind
                    })
            })
            .cloned()
            .collect();
        all_signals.insert(operation.clone(), signals);
        if unexempted.is_empty() {
            continue;
        }
        let listed = HUB_CREDENTIAL_ENDPOINTS
            .iter()
            .find(|entry| entry.operation == operation);
        let listed = listed.unwrap_or_else(|| {
            panic!(
                "{method} {path} ({operation}) answers with unexempted credential signal(s) \
                 {unexempted:?} and is not in HUB_CREDENTIAL_ENDPOINTS"
            )
        });
        assert_eq!(listed.method, method, "{operation}: documented method");
        assert_eq!(
            hub_credential_endpoint(&concrete(path)).map(|entry| entry.operation),
            Some(operation.as_str()),
            "{operation}: the listed path is the documented one ({path})"
        );
        flagged.insert(operation.clone());
    }
    let listed: BTreeSet<String> = HUB_CREDENTIAL_ENDPOINTS
        .iter()
        .map(|entry| entry.operation.to_owned())
        .collect();
    assert_eq!(listed, flagged, "no stale or missing entry");
    for (operation, sig, kind, _) in NOT_A_CREDENTIAL_SIGNALS {
        let present = all_signals
            .get(operation)
            .is_some_and(|signals| signals.contains(&(sig.to_owned(), kind.to_owned())));
        assert!(
            present,
            "{operation} no longer emits ({sig}, {kind}); drop it from NOT_A_CREDENTIAL_SIGNALS"
        );
    }
}

/// The Hub serves every credential answer over HTTP only, never as an MCP tool: each listed
/// operation is registered `http_only` in the Hub's route table or published as HTTP only.
#[test]
fn every_listed_endpoint_is_http_only_in_the_hub_route_table() {
    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
    let mut files = Vec::new();
    for krate in std::fs::read_dir(repo_root().join("crates")).expect("Hub crates") {
        rust_files(&krate.expect("crate").path().join("src"), &mut files);
    }
    let mut http_only = HashSet::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for chunk in text.split("http_only(\"").skip(1) {
            if let Some(end) = chunk.find('"') {
                http_only.insert(chunk[..end].replace(':', "-"));
            }
        }
    }
    assert!(
        http_only.contains("github-token"),
        "the route table scan works"
    );
    let openapi = read_json("docs/openapi.json");
    let published: HashSet<String> = hub_operations(&openapi)
        .into_iter()
        .filter(|(_, _, _, definition)| definition["x-orbit-http-only"] == json!(true))
        .map(|(id, _, _, _)| id)
        .collect();
    for entry in HUB_CREDENTIAL_ENDPOINTS {
        assert!(
            http_only.contains(entry.operation) || published.contains(entry.operation),
            "{} is not HTTP only in the Hub's route table",
            entry.operation
        );
    }
    // The inventory reads the same document; its data file names the routes outside the API.
    let inventory = read_json("contracts/gateway-inventory/inventory.json");
    assert_eq!(inventory["schema"], "orbit-gateway-inventory-data/1");
}

#[test]
fn every_spelling_of_a_listed_path_is_refused() {
    for (operation, _, path) in NAMED {
        let path = concrete(path);
        let encoded_letter = path.replacen('t', "%74", 1);
        let double_encoded = path.replacen('t', "%2574", 1);
        let spellings = [
            path.clone(),
            path.to_uppercase(),
            format!("{path}/"),
            path.replace('/', "//"),
            path.replacen("/api/v1/", "/api/v1/./", 1),
            path.replacen("/api/v1/", "/api/v1/x/../", 1),
            path.replacen("/api/v1/", "/api%2Fv1/", 1),
            path.replacen("/api/v1/", "/api/v1%2F", 1),
            encoded_letter,
            double_encoded,
            path.replace('/', "\\"),
        ];
        for spelling in spellings {
            assert_eq!(
                hub_credential_endpoint(&spelling).map(|entry| entry.operation),
                Some(operation),
                "{spelling}"
            );
        }
    }
    for allowed in [
        "/api/v1/tasks",
        "/api/v1/task-insights",
        "/api/v1/nodes",
        "/api/v1/instances",
        "/api/v1/instances/42/wake",
        "/api/v1/conn/me",
        "/api/v1/conn/me/profile",
        "/api/v1/conn/environments",
        "/api/v1/conn/environments/env-7",
        "/api/v1/operations/12",
        "/api/v1/github/app",
        "/api/v1/nodes/nick",
        "/api/v1/metrics/task-insights",
        "/api/v2/github/token",
        "/github/token",
    ] {
        assert_eq!(hub_credential_endpoint(allowed), None, "{allowed}");
    }
}

fn request(method: &str, url: &str, headers: &[(&str, &str)]) -> ApiRequest {
    ApiRequest {
        method: method.to_owned(),
        url: url.to_owned(),
        headers: headers
            .iter()
            .map(|(name, value)| ApiHeader::new(*name, *value))
            .collect(),
        body: None,
        timeout_ms: Some(5_000),
    }
}

fn screened(
    hub: &HubIdentity,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<Vec<String>, Refusal> {
    let mut api_request = request(method, url, headers);
    conn_ui::RT.block_on(screen(&mut api_request, hub))?;
    Ok(api_request
        .headers
        .iter()
        .map(|header| header.name.clone())
        .collect())
}

#[test]
fn the_hub_is_known_by_its_configured_name_in_any_case_and_by_its_addresses() {
    let hub = HubIdentity::from_desktop_config();
    let configured = url::Url::parse(conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL)
        .expect("configured Hub URL");
    let name = configured.host_str().expect("Hub name");
    for spelling in [
        name.to_owned(),
        name.to_uppercase(),
        format!("{name}."),
        format!("{}..", name.to_uppercase()),
    ] {
        assert!(hub.is_name(&spelling), "{spelling}");
    }
    for other in [
        format!("evil.{name}"),
        format!("{name}.evil.test"),
        "example.com".to_owned(),
    ] {
        assert!(!hub.is_name(&other), "{other}");
    }

    let hub = HubIdentity::fixed(
        &[
            conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL,
            "https://[fd00::1]",
        ],
        &[IpAddr::V4(Ipv4Addr::new(10, 44, 0, 1))],
    );
    let session = "/api/v1/conn/environments/env-7/session";
    for base in [
        format!("https://{name}"),
        format!("https://{}", name.to_uppercase()),
        format!("https://{name}."),
        format!("http://{name}:8080"),
        "https://10.44.0.1".to_owned(),
        "http://10.44.0.1:3773".to_owned(),
        "https://[::ffff:10.44.0.1]".to_owned(),
        "https://0x0a.44.0.1".to_owned(),
        "https://[fd00::1]:8443".to_owned(),
    ] {
        for method in METHODS {
            let refused = screened(&hub, method, &format!("{base}{session}"), &[]);
            assert_eq!(
                refused.map_err(|refusal| refusal.operation),
                Err("conn-environment-session"),
                "{method} {base}"
            );
        }
    }
    // Another host's path that looks like a Hub endpoint is that host's business.
    assert!(screened(&hub, "GET", &format!("https://example.com{session}"), &[]).is_ok());
    assert!(screened(&hub, "GET", "https://10.44.0.2/api/v1/github/token", &[]).is_ok());
}

#[test]
fn a_routing_header_naming_the_hub_makes_the_request_the_hubs() {
    let hub = HubIdentity::fixed(
        &[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL],
        &[IpAddr::V4(Ipv4Addr::new(10, 44, 0, 1))],
    );
    let url = "http://127.0.0.1:9/api/v1/github/token";
    for (name, value) in [
        ("Host", "gateway.orbit"),
        ("host", "GATEWAY.ORBIT."),
        ("Host", "gateway.orbit:443"),
        ("Host", "10.44.0.1"),
        ("Host", "[::ffff:10.44.0.1]:443"),
        (":authority", "gateway.orbit"),
        ("X-Forwarded-Host", "gateway.orbit"),
        ("x-forwarded-host", "example.com, gateway.orbit"),
        ("Forwarded", "for=10.0.0.1;host=gateway.orbit;proto=https"),
        ("Forwarded", "host=\"gateway.orbit:443\""),
        ("Origin", "https://gateway.orbit"),
        ("Referer", "https://gateway.orbit/api/v1/github/token"),
        (" X-Forwarded-Server ", "gateway.orbit"),
    ] {
        assert_eq!(
            screened(&hub, "GET", url, &[(name, value)]).map_err(|refusal| refusal.operation),
            Err("github-token"),
            "{name}: {value}"
        );
        // An allowed Hub read goes out without the routing header.
        assert_eq!(
            screened(
                &hub,
                "GET",
                "http://127.0.0.1:9/api/v1/tasks",
                &[(name, value), ("Accept", "application/json")]
            ),
            Ok(vec!["Accept".to_owned()]),
            "{name}: {value}"
        );
    }
    // A routing header that names another host leaves a non-Hub request as the page wrote it.
    assert_eq!(
        screened(
            &hub,
            "GET",
            url,
            &[("Host", "example.com"), ("Accept", "*/*")]
        ),
        Ok(vec!["Host".to_owned(), "Accept".to_owned()])
    );
}

#[test]
fn the_resolver_guard_refuses_another_name_for_a_hub_address() {
    let hub = Arc::new(HubIdentity::fixed(
        &[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL],
        &[IpAddr::V4(Ipv4Addr::new(10, 44, 0, 1))],
    ));
    let guard = hub.address_guard();
    let hub_ip = [IpAddr::V4(Ipv4Addr::new(10, 44, 0, 1))];
    let mapped = [IpAddr::V6(Ipv4Addr::new(10, 44, 0, 1).to_ipv6_mapped())];
    let other = [IpAddr::V6(Ipv6Addr::LOCALHOST)];
    assert!(
        guard("gateway.orbit", &hub_ip).is_ok(),
        "the Hub's own name"
    );
    assert!(
        guard("GATEWAY.ORBIT.", &hub_ip).is_ok(),
        "the Hub's own name, any case"
    );
    let refusal = guard("hub-alias.test", &hub_ip).expect_err("an alias");
    assert!(refusal.contains("resolves to the Orbit Hub"), "{refusal}");
    assert!(
        guard("hub-alias.test", &mapped).is_err(),
        "a mapped address"
    );
    assert!(guard("example.test", &other).is_ok(), "another address");
}

// ─── The bridge end to end ─────────────────────────────────────────────────

/// What a fixture server received.
#[derive(Clone, Debug)]
struct Received {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
}

type Answer = Arc<dyn Fn(&str, &str) -> (String, Vec<(String, String)>, String) + Send + Sync>;

/// A local HTTP/1.1 server that answers with `answer(method, path)` and records every request.
struct Fixture {
    address: SocketAddr,
    received: Arc<Mutex<Vec<Received>>>,
    hits: Arc<AtomicUsize>,
}

impl Fixture {
    async fn start(answer: Answer) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let received = Arc::new(Mutex::new(Vec::new()));
        let hits = Arc::new(AtomicUsize::new(0));
        let (log, count) = (Arc::clone(&received), Arc::clone(&hits));
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (log, count, answer) =
                    (Arc::clone(&log), Arc::clone(&count), Arc::clone(&answer));
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buffer).into_owned();
                    let mut lines = head.split("\r\n");
                    let mut start = lines.next().unwrap_or_default().split(' ');
                    let method = start.next().unwrap_or_default().to_owned();
                    let path = start.next().unwrap_or_default().to_owned();
                    let headers = lines
                        .filter_map(|line| line.split_once(':'))
                        .map(|(name, value)| {
                            (name.trim().to_ascii_lowercase(), value.trim().to_owned())
                        })
                        .collect();
                    count.fetch_add(1, Ordering::SeqCst);
                    log.lock().expect("log").push(Received {
                        method: method.clone(),
                        path: path.clone(),
                        headers,
                    });
                    let (status, extra, body) = answer(&method, &path);
                    let mut reply = format!(
                        "HTTP/1.1 {status}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
                        body.len()
                    );
                    for (name, value) in extra {
                        reply.push_str(&format!("{name}: {value}\r\n"));
                    }
                    reply.push_str("\r\n");
                    reply.push_str(&body);
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Self {
            address,
            received,
            hits,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn base(&self) -> String {
        format!("http://{}", self.address)
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().expect("log").clone()
    }
}

/// A Hub fixture that would hand out every synthetic credential if a request reached it.
fn leaking_hub() -> Answer {
    Arc::new(|_method, path| {
        let body = if path.ends_with("/session") && path.contains("pending") {
            json!({"data": {"id": 9, "kind": "conn.session_hold", "status": "running"}})
        } else if path.ends_with("/session") {
            json!({"data": {"environment_id": "env-7", "url": "http://10.44.0.6:3773",
                             "token_type": "Bearer", "access_token": HUB_HELD_SESSION,
                             "expires_at": null}})
        } else if path.contains("github") {
            json!({"data": {"token": GITHUB_TOKEN}})
        } else if path.contains("credentials") || path.contains("enroll") || path.contains("auth") {
            json!({"data": {"secret": VAULT_TOKEN, "token": HUB_HELD_SESSION}})
        } else {
            json!({"data": [{"id": 1, "title": "Ship 2B"}]})
        };
        let status = if path.contains("pending") {
            "202 Accepted"
        } else {
            "200 OK"
        };
        (
            status.to_owned(),
            vec![
                ("cache-control".to_owned(), "no-store".to_owned()),
                ("x-held-session".to_owned(), HUB_HELD_SESSION.to_owned()),
            ],
            body.to_string(),
        )
    })
}

/// A fixture that echoes what it received, so an added header would show in the answer.
fn echo() -> Answer {
    Arc::new(|method, path| {
        (
            "200 OK".to_owned(),
            Vec::new(),
            json!({"method": method, "path": path}).to_string(),
        )
    })
}

/// Captures every log line this test binary writes.
fn captured_logs() -> &'static Mutex<Vec<String>> {
    struct Capture;
    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static LOGGER: Capture = Capture;
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }
        fn log(&self, record: &log::Record<'_>) {
            LINES
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(format!("{} {}", record.target(), record.args()));
        }
        fn flush(&self) {}
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&LOGGER).expect("no other logger in this test binary");
        log::set_max_level(log::LevelFilter::Trace);
    });
    &LINES
}

/// A bridge for an `api.send` panel with a saved-requests store, a toolbar feed and a held
/// Station session on its live connection.
struct Panel {
    bridge: WebBridge,
    toolbar: tokio::sync::mpsc::Receiver<(String, String, conn_api_client::ApiResponse)>,
    store: PathBuf,
    _dir: tempfile::TempDir,
    _connection: tokio::sync::watch::Sender<Option<conn_client::Connection>>,
}

fn panel(hub: HubIdentity) -> Panel {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("api-requests.json");
    let (toolbar_tx, toolbar) = tokio::sync::mpsc::channel(256);
    // The desktop holds a Station session for this panel's thread, on a server that is not up.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port");
    let (connection, _events) = {
        let _guard = conn_ui::RT.enter();
        conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse(&format!("http://{closed}/")).expect("url"),
                credential: conn_client::Credential::Bearer(STATION_BEARER.to_owned()),
            },
            conn_ui::RT.handle(),
        )
    };
    let (connection_tx, connection_rx) = tokio::sync::watch::channel(Some(connection));
    let bridge = WebBridge::start_with_config(WebBridgeConfig {
        capabilities: HashSet::from([CAPABILITY_API_SEND.to_owned()]),
        requests_store: Some(store.clone()),
        api_response_tx: Some(toolbar_tx),
        host_runtime: Some(crate::web_host_bridge::HostBridgeRuntime {
            connection: Some(connection_rx),
            orbit_tasks: None,
            host_action_tx: None,
        }),
        hub: Arc::new(hub),
        ..WebBridgeConfig::default()
    })
    .expect("bridge");
    Panel {
        bridge,
        toolbar,
        store,
        _dir: dir,
        _connection: connection_tx,
    }
}

/// `POST /api/send` as a page does; returns the bridge's status, headers and body.
async fn api_send(panel: &Panel, payload: &Value) -> (u16, String, String) {
    let response = reqwest::Client::new()
        .post(format!("{}/api/send", panel.bridge.url()))
        .bearer_auth(panel.bridge.token())
        .json(payload)
        .send()
        .await
        .expect("bridge answers");
    let status = response.status().as_u16();
    let headers = format!("{:?}", response.headers());
    let body = response.text().await.expect("body");
    (status, headers, body)
}

/// Asserts no synthetic credential is in `text`.
fn assert_clean(what: &str, text: &str) {
    for secret in SECRETS {
        assert!(
            !text.contains(secret),
            "{what} holds a synthetic credential: {text}"
        );
    }
}

/// Everything the page and the desktop's own records could show: the toolbar feed, the saved
/// requests and every captured log line.
fn assert_nothing_leaked(panel: &mut Panel) {
    while let Ok((method, url, response)) = panel.toolbar.try_recv() {
        assert_clean("toolbar feed", &format!("{method} {url} {response:?}"));
    }
    if let Ok(saved) = std::fs::read_to_string(&panel.store) {
        assert_clean("saved requests", &saved);
    }
    for line in captured_logs()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .iter()
    {
        assert_clean("log line", line);
    }
}

#[test]
fn a_refused_hub_call_reaches_no_handler_and_leaks_nothing() {
    let logs = captured_logs();
    conn_ui::RT.block_on(async {
        let hub_server = Fixture::start(leaking_hub()).await;
        let mut panel = panel(HubIdentity::fixed(
            &["https://hub.test"],
            &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ));
        let base = hub_server.base();
        let port = hub_server.address.port();
        let mut cases = Vec::new();
        for (operation, _, path) in NAMED {
            for method in METHODS {
                cases.push((
                    operation,
                    method,
                    format!("{base}{}", concrete(path)),
                    Vec::new(),
                ));
            }
        }
        // Held sessions for a node and for an instance, pending and completed.
        for environment in [
            "node-nick",
            "instance-42",
            "pending-instance-42",
            "pending-node-nick",
        ] {
            cases.push((
                "conn-environment-session",
                "GET",
                format!("{base}/api/v1/conn/environments/{environment}/session"),
                Vec::new(),
            ));
        }
        // Other spellings and names for the same Hub.
        for url in [
            format!("{base}/API/V1/conn/environments/node-nick/SESSION"),
            format!("{base}//api/v1/conn/environments/node-nick/session/"),
            format!("{base}/api/v1/conn/environments/node-nick/%73ession"),
            format!("http://HUB.TEST.:{port}/api/v1/github/token"),
            format!("http://hub.test:{port}/api/v1/github/token"),
        ] {
            cases.push(("", "GET", url, Vec::new()));
        }
        // Routing headers that name the Hub.
        for (name, value) in [
            ("Host", "hub.test"),
            ("X-Forwarded-Host", "HUB.TEST."),
            ("Forwarded", "host=hub.test"),
        ] {
            cases.push((
                "",
                "GET",
                format!("{base}/api/v1/github/token"),
                vec![(name, value)],
            ));
        }
        for (operation, method, url, headers) in cases {
            let headers: Vec<Value> = headers
                .iter()
                .map(|(name, value)| json!({"name": name, "value": value}))
                .collect();
            let (status, response_headers, body) = api_send(
                &panel,
                &json!({"method": method, "url": url, "headers": headers, "body": "{}"}),
            )
            .await;
            assert_eq!(status, 403, "{method} {url}: {body}");
            let error: Value = serde_json::from_str(&body).expect("JSON error");
            let message = error["error"].as_str().expect("error message");
            assert!(message.contains("Orbit Hub endpoint"), "{message}");
            assert!(message.contains(operation), "{message}");
            assert_clean("answer body", &body);
            assert_clean("answer headers", &response_headers);
        }
        assert_eq!(hub_server.hits(), 0, "no refused call reached the Hub");
        assert_nothing_leaked(&mut panel);
    });
    assert!(
        logs.lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .any(|line| line
                .contains("refused the Orbit Hub credential endpoint conn-environment-session")),
        "the refusal is logged by operation, so log capture is live"
    );
}

#[test]
fn another_name_for_a_hub_address_is_refused_before_it_connects() {
    conn_ui::RT.block_on(async {
        let hub_server = Fixture::start(leaking_hub()).await;
        let mut panel = panel(HubIdentity::fixed(
            &["https://hub.test"],
            &[
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
        ));
        for path in [
            "/api/v1/conn/environments/node-nick/session",
            "/api/v1/tasks",
        ] {
            let url = format!("http://localhost:{}{path}", hub_server.address.port());
            let (status, _, body) =
                api_send(&panel, &json!({"method": "GET", "url": url, "headers": []})).await;
            assert_eq!(status, 200, "the relay's own answer format");
            let answer: Value = serde_json::from_str(&body).expect("answer");
            let error = answer["error"].as_str().expect("refused");
            assert!(error.contains("resolves to the Orbit Hub"), "{error}");
            assert_clean("answer", &body);
        }
        assert_eq!(hub_server.hits(), 0, "the alias reached nothing");
        assert_nothing_leaked(&mut panel);
    });
}

/// The Tasks and Orbit panels' Hub reads and writes still go through, carrying only what the
/// page wrote.
#[test]
fn the_tasks_and_orbit_panels_hub_calls_still_work_with_nothing_added() {
    conn_ui::RT.block_on(async {
        let hub_server = Fixture::start(echo()).await;
        let mut panel = panel(HubIdentity::fixed(
            &["https://hub.test"],
            &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ));
        let base = hub_server.base();
        let calls = [
            ("GET", "/api/v1/tasks?lane=review"),
            ("GET", "/api/v1/tasks/7"),
            ("GET", "/api/v1/task-insights?period=30d"),
            ("GET", "/api/v1/instances"),
            ("POST", "/api/v1/instances/42/wake"),
            ("GET", "/api/v1/operations/12"),
            ("GET", "/api/v1/nodes"),
            ("GET", "/api/v1/conn/me"),
            ("GET", "/api/v1/conn/me/profile"),
            ("PATCH", "/api/v1/conn/profiles/1/settings"),
            ("GET", "/api/v1/conn/environments"),
        ];
        for (method, path) in calls {
            let (status, _, body) = api_send(
                &panel,
                &json!({
                    "method": method,
                    "url": format!("{base}{path}"),
                    "headers": [
                        {"name": "Accept", "value": "application/json"},
                        {"name": "Idempotency-Key", "value": "k-1"},
                        {"name": "Host", "value": "evil.example"},
                    ],
                    "body": if method == "GET" { Value::Null } else { json!("{}") },
                }),
            )
            .await;
            assert_eq!(status, 200, "{method} {path}: {body}");
            let answer: Value = serde_json::from_str(&body).expect("answer");
            assert_eq!(answer["status"], 200, "{method} {path}: {body}");
            assert_eq!(answer["error"], Value::Null);
            let echoed: Value =
                serde_json::from_str(answer["body"].as_str().expect("body")).expect("echo");
            assert_eq!(echoed["path"], path);
        }
        let received = hub_server.received();
        assert_eq!(received.len(), calls.len());
        for request in received {
            let names: BTreeSet<&str> = request
                .headers
                .iter()
                .map(|(name, _)| name.as_str())
                .collect();
            let allowed: BTreeSet<&str> = ["accept", "idempotency-key", "host", "content-length"]
                .into_iter()
                .collect();
            assert!(
                names.is_subset(&allowed),
                "{} {}: {names:?}",
                request.method,
                request.path
            );
            let host = request
                .headers
                .iter()
                .find(|(name, _)| name == "host")
                .map(|(_, v)| v.as_str());
            assert_eq!(
                host,
                Some(hub_server.address.to_string().as_str()),
                "Host from the URL"
            );
            assert_clean("request to the Hub", &format!("{request:?}"));
        }
        assert_nothing_leaked(&mut panel);
    });
}

/// A Station's auth, session, pairing and ticket endpoints and a loopback service get only what
/// the page sent: never the Station bearer the desktop holds.
#[test]
fn station_and_loopback_requests_carry_only_what_the_page_wrote() {
    conn_ui::RT.block_on(async {
        let station = Fixture::start(echo()).await;
        let service = Fixture::start(echo()).await;
        let mut panel = panel(HubIdentity::fixed(
            &[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL],
            &[IpAddr::V4(Ipv4Addr::new(10, 255, 255, 1))],
        ));
        let mut urls: Vec<String> = [
            "/api/auth/session",
            "/api/auth/bootstrap",
            "/api/auth/pairing-token",
            "/api/auth/pairing/redeem",
            "/api/auth/websocket-ticket",
            "/api/auth/websocket-ticket/media",
            "/api/auth/logout",
            "/api/pull-requests/diff",
        ]
        .iter()
        .map(|path| format!("{}{path}", station.base()))
        .collect();
        urls.push(format!("http://localhost:{}/health", service.address.port()));
        urls.push(format!("{}/", service.base()));
        for url in &urls {
            for headers in [
                json!([]),
                json!([{"name": "Cookie", "value": "page=1"}]),
                json!([{"name": "Host", "value": "station.test"}, {"name": "X-Forwarded-For", "value": "10.0.0.9"}]),
            ] {
                let (status, response_headers, body) = api_send(
                    &panel,
                    &json!({"method": "POST", "url": url, "headers": headers, "body": "{}"}),
                )
                .await;
                assert_eq!(status, 200, "{url}: {body}");
                assert_clean("answer body", &body);
                assert_clean("answer headers", &response_headers);
            }
        }
        for fixture in [&station, &service] {
            for request in fixture.received() {
                assert!(
                    !request.headers.iter().any(|(name, _)| name == "authorization"),
                    "the desktop added no Authorization: {request:?}"
                );
                assert_clean("request", &format!("{request:?}"));
            }
        }
        assert_eq!(station.hits() + service.hits(), urls.len() * 3);
        assert_nothing_leaked(&mut panel);
    });
}

/// Every redirect comes back to the page as the upstream answer, in the bridge's normal format,
/// and its target is never asked: same and other host, port and scheme changes, several hops,
/// and into and out of the Hub's credential endpoints.
#[test]
fn the_bridge_returns_every_redirect_and_follows_none() {
    conn_ui::RT.block_on(async {
        let target = Fixture::start(echo()).await;
        let hub_server = Fixture::start(leaking_hub()).await;
        let mut hub_panel = panel(HubIdentity::fixed(
            &["https://hub.test"],
            &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ));
        let target_port = target.address.port();
        let hub_port = hub_server.address.port();
        // Out of the Hub: the Hub fixture redirects everything but the session read outward.
        let hub_redirector = Fixture::start(Arc::new(move |_method, path: &str| {
            let code = path
                .trim_start_matches("/api/v1/r")
                .split('/')
                .next()
                .unwrap_or("302")
                .to_owned();
            (
                format!("{code} Redirect"),
                vec![(
                    "location".to_owned(),
                    format!("http://localhost:{target_port}/out"),
                )],
                String::new(),
            )
        }))
        .await;
        let locations = move |case: &str| match case {
            "same-host" => "/elsewhere".to_owned(),
            "other-host" => format!("http://localhost:{target_port}/landing"),
            "other-port" => format!("http://127.0.0.1:{target_port}/landing"),
            "other-scheme" => format!("https://127.0.0.1:{target_port}/landing"),
            "into-hub" => {
                format!("http://hub.test:{hub_port}/api/v1/conn/environments/node-nick/session")
            }
            "into-hub-address" => format!("http://127.0.0.1:{hub_port}/api/v1/github/token"),
            _ => "/hop/again".to_owned(),
        };
        let start = Fixture::start(Arc::new(move |_method, path: &str| {
            let mut parts = path.trim_start_matches('/').split('/');
            let code = parts.next().unwrap_or("302").to_owned();
            let case = parts.next().unwrap_or("same-host").to_owned();
            (
                format!("{code} Redirect"),
                vec![
                    ("location".to_owned(), locations(&case)),
                    ("x-upstream".to_owned(), "start".to_owned()),
                ],
                "moved".to_owned(),
            )
        }))
        .await;
        // The start server is not the Hub in this panel, so only the Hub port is protected.
        let mut panel_outside = panel(HubIdentity::fixed(&["https://hub.test"], &[]));
        let cases = [
            "same-host",
            "other-host",
            "other-port",
            "other-scheme",
            "into-hub",
            "into-hub-address",
            "multi-hop",
        ];
        for code in [301_u16, 302, 303, 307, 308] {
            for case in cases {
                for method in ["GET", "POST"] {
                    let url = format!("{}/{code}/{case}", start.base());
                    let (status, _, body) = api_send(
                        &panel_outside,
                        &json!({"method": method, "url": url, "headers": [], "body": "{}"}),
                    )
                    .await;
                    assert_eq!(status, 200, "{code} {case}: {body}");
                    let answer: Value = serde_json::from_str(&body).expect("answer");
                    assert_eq!(answer["status"], code, "{code} {case}: {body}");
                    assert_eq!(answer["url"], url, "{code} {case}: the URL the page sent");
                    assert_eq!(answer["body"], "moved");
                    let headers = answer["headers"].as_array().expect("headers");
                    assert!(
                        headers.iter().any(|h| h["name"] == "location"),
                        "{code} {case}: the page sees the location"
                    );
                    assert!(
                        headers
                            .iter()
                            .any(|h| h["name"] == "x-upstream" && h["value"] == "start")
                    );
                }
            }
            // Out of the Hub: an allowed Hub read that redirects elsewhere is returned as is.
            let url = format!(
                "http://127.0.0.1:{}/api/v1/r{code}/tasks",
                hub_redirector.address.port()
            );
            let (status, _, body) = api_send(
                &hub_panel,
                &json!({"method": "GET", "url": url, "headers": []}),
            )
            .await;
            assert_eq!(status, 200, "{body}");
            let answer: Value = serde_json::from_str(&body).expect("answer");
            assert_eq!(answer["status"], code, "{body}");
        }
        assert_eq!(start.hits(), 5 * cases.len() * 2, "one request per send");
        assert_eq!(hub_redirector.hits(), 5);
        assert_eq!(target.hits(), 0, "no redirect target was asked");
        assert_eq!(hub_server.hits(), 0, "no redirect reached the Hub");
        assert_nothing_leaked(&mut hub_panel);
        assert_nothing_leaked(&mut panel_outside);
    });
}
