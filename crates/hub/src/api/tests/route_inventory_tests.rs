//! The registered route catalogue, read from the real router of the test application, for the Hub inventory
//! (`contracts/hub_inventory.py`). With `ORBIT_ROUTE_EXPORT=<file>` the test writes it there as JSON; without it,
//! the test still checks what the export relies on. It changes no route: it reads `catalogue()`, the access scope
//! `admit_caller` would pick, the idempotency table and, per route, the real router's answer to a request from an
//! address that is no peer.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use axum::http::StatusCode;
use laravel::Application;
use serde_json::{Value, json};

use super::HubRequests;
use crate::access::{self, Scope};
use crate::api::idempotency::{CLUSTER_ENDPOINTS, ENDPOINTS, Endpoint, Scope as Replay, normalize};
use crate::extensions::is_test_only;
use crate::mcp::tool_name;
use orbit_extension::Operation;

/// No node has this address, so the Hub knows no peer for it.
const STRANGER: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 250);
const SCHEMA: &str = "orbit-hub-routes/1";

/// A stand-in value for a path parameter: an Operation id must be a UUID and an Instance id a number, as
/// `access::scope` reads them.
fn stand_in(name: &str) -> &'static str {
    match name {
        "id" => "00000000-0000-4000-8000-000000000001",
        "instance" => "1",
        _ => "inventory",
    }
}

fn parameters(path: &str) -> Vec<(String, String)> {
    path.split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
        .map(|name| (name.to_owned(), stand_in(name).to_owned()))
        .collect()
}

fn concrete(path: &str) -> String {
    path.split('/')
        .map(
            |segment| match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) => stand_in(name),
                None => segment,
            },
        )
        .collect::<Vec<_>>()
        .join("/")
}

/// The access scope `admit_caller` checks for this route, by kind.
fn access(operation: &Operation) -> &'static str {
    if operation.peer {
        return "peer";
    }
    let params = parameters(&operation.path);
    if operation.extension.is_some() && params.iter().any(|(name, _)| name == "project") {
        return "project";
    }
    match access::scope(&operation.method, &operation.path, &params) {
        Scope::Hub => "hub",
        Scope::Peer => "peer",
        Scope::Collection => "collection",
        Scope::Node(_) => "node",
        Scope::Nodes(_) => "nodes",
        Scope::Instance(_) => "instance",
        Scope::Project(_) => "project",
        Scope::Operation(_) => "operation",
        Scope::Deployment(_) => "deployment",
        Scope::Conn(_) => "conn",
    }
}

fn idempotency(operation: &Operation) -> Value {
    let shape = normalize(&operation.path);
    let found: Vec<&Endpoint> = ENDPOINTS
        .iter()
        .chain(CLUSTER_ENDPOINTS)
        .filter(|e| e.method == operation.method.as_str() && e.path == shape)
        .collect();
    assert!(
        found.len() <= 1,
        "{} {} has two idempotency rows",
        operation.method,
        operation.path
    );
    found.first().map_or(Value::Null, |endpoint| {
        let scope = match endpoint.scope {
            Replay::Fixed(kind) => format!("fixed:{kind}"),
            Replay::Cluster(command, status) => format!("cluster:{command}:{}", status.as_u16()),
            Replay::DatabaseQuery => "database-query".to_owned(),
            Replay::FirewallRule => "firewall-rule".to_owned(),
            Replay::StoredDigest => "stored-digest".to_owned(),
        };
        json!({
            "scope": scope,
            "secret_inputs": endpoint.secret_inputs,
            "streaming": endpoint.streaming,
        })
    })
}

/// `peer` when the real router refuses a caller that is no peer before the handler runs, `open` when the route's
/// own check answers (the health probe, GitHub's signed callbacks, grant downloads).
async fn admission(app: &Application, operation: &Operation) -> &'static str {
    let response = app
        .request(operation.method.clone(), concrete(&operation.path))
        .with_ip(STRANGER)
        .await;
    let refused = response.status() == StatusCode::FORBIDDEN
        && response.text().contains("peer.identity_unknown");
    if refused { "peer" } else { "open" }
}

#[laravel::test(app = crate::app::testing)]
async fn registered_routes_export_with_admission_and_idempotency(app: Application) {
    let catalogue = crate::api::catalogue();
    assert!(
        !catalogue.is_empty(),
        "the test application registered its routes"
    );

    let mut seen = BTreeSet::new();
    let mut routes = Vec::new();
    for operation in catalogue {
        assert!(
            seen.insert((operation.method.to_string(), normalize(&operation.path))),
            "{} {} is registered twice",
            operation.method,
            operation.path
        );
        routes.push(json!({
            "name": operation.name,
            "id": tool_name(operation),
            "method": operation.method.as_str(),
            "path": operation.path,
            "tool": operation.tool,
            "extension": operation.extension,
            "peer": operation.peer,
            "audit": operation.audit(),
            "test_only": is_test_only(operation),
            "tool_input": operation.tool_input.is_some(),
            "admission": admission(&app, operation).await,
            "access": access(operation),
            "idempotency": idempotency(operation),
        }));
    }

    // Every idempotency row names a registered route, so a row cannot outlive its route unnoticed.
    for endpoint in ENDPOINTS.iter().chain(CLUSTER_ENDPOINTS) {
        assert!(
            seen.contains(&(endpoint.method.to_owned(), endpoint.path.to_owned())),
            "idempotency row {} {} names no route",
            endpoint.method,
            endpoint.path
        );
    }
    // The probe is real: an unknown address is refused on an ordinary route and admitted to the health probe.
    let by_name = |name: &str| catalogue.iter().find(|op| op.name == name).unwrap();
    assert_eq!(admission(&app, by_name("node:list")).await, "peer");
    assert_eq!(admission(&app, by_name("hub:health")).await, "open");

    routes.sort_by(|a, b| {
        (a["path"].as_str(), a["method"].as_str()).cmp(&(b["path"].as_str(), b["method"].as_str()))
    });
    if let Some(export) = std::env::var_os("ORBIT_ROUTE_EXPORT") {
        let document = json!({"schema": SCHEMA, "routes": routes});
        let mut text = serde_json::to_string_pretty(&document).unwrap();
        text.push('\n');
        std::fs::write(export, text).unwrap();
    }
}
