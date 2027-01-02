//! The `/api/send` refusal list against the Hub: every listed credential endpoint is named and
//! refused at its documented path, the list is exactly the Hub answers that can carry a credential
//! in `docs/openapi.json`, and each is HTTP only in the Hub's route table. Spellings, the Hub by
//! name, address and routing header, and the resolver guard are `conn-orbit`'s
//! `bridge_guard_tests`; `http_tests` runs the guard through this service's `/api/send`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use conn_orbit::panels::bridge_guard::{HUB_CREDENTIAL_ENDPOINTS, hub_credential_endpoint};
use serde_json::{Value, json};

/// Every listed endpoint by its documented method and path, so each one is named here.
const NAMED: [(&str, &str, &str); 19] = [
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
    (
        "node-bus-certificate",
        "POST",
        "/api/v1/nodes/bus-certificate",
    ),
    ("metrics-credentials", "GET", "/api/v1/metrics/credentials"),
    ("realtime-auth", "POST", "/api/v1/realtime/auth"),
    (
        "route-cache-token",
        "GET",
        "/api/v1/routes/{route}/cache/token",
    ),
    (
        "devices-node-token",
        "POST",
        "/api/v1/nodes/{node}/devices/token",
    ),
    (
        "remote-control-node-token",
        "POST",
        "/api/v1/nodes/{node}/remote-control/token",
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
/// Also parsed by `contracts/test_hub_inventory.py` so OpenAPI edits fail fast on Linux.
const NOT_A_CREDENTIAL_SIGNALS: [(&str, &str, &str, &str); 4] = [
    (
        "metrics-counters",
        "no-store",
        "",
        "a Prometheus scrape sent with Cache-Control: no-store; it has no credential field",
    ),
    (
        "metrics-bus",
        "no-store",
        "",
        "a Prometheus scrape sent with Cache-Control: no-store; it has no credential field",
    ),
    (
        "metrics-task-insights",
        "no-store",
        "",
        "a Prometheus scrape sent with Cache-Control: no-store; it has no credential field",
    ),
    (
        "hub-release-storage-show",
        "field:credentials_configured",
        "boolean",
        "returns only a credentials_configured boolean; credential values are never returned",
    ),
];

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
/// `crates/hub/src/api/realtime.rs`), applied to an OpenAPI response and returning every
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
/// in the document `contracts/hub-inventory` checks against the Hub's route table.
#[test]
fn the_list_is_every_hub_answer_that_can_carry_a_credential() {
    let openapi = read_json("docs/openapi.json");
    let operations = hub_operations(&openapi);
    let mut all_signals: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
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
    let inventory = read_json("contracts/hub-inventory/inventory.json");
    assert_eq!(inventory["schema"], "orbit-hub-inventory-data/1");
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
        "/api/v1/metrics/counters",
        "/api/v1/metrics/bus",
        "/api/v2/github/token",
        "/github/token",
    ] {
        assert_eq!(hub_credential_endpoint(allowed), None, "{allowed}");
    }
}
