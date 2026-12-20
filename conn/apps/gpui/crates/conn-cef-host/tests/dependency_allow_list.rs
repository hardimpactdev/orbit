//! The host's production dependency graph stays small and Commander-free.
//!
//! Walks the locked `cargo metadata` resolve graph from `conn-cef-host` through normal
//! (non-dev, non-build) dependencies on every target, and fails when any package on the way is
//! GPUI, a Commander or web-panel crate, MCP or Nodes, or when a workspace-local crate other than
//! the allowed three appears.

#![expect(clippy::expect_used, reason = "test assertions panic")]

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::OnceLock;

/// The only path (workspace-local) crates the host may link.
const LOCAL_ALLOW_LIST: &[&str] = &["conn-cef-host", "conn-web", "conn-web-proto"];

/// Name fragments no package in the graph may carry.
const DENIED_FRAGMENTS: &[&str] = &[
    "gpui",
    "conn-app",
    "conn-client",
    "conn-panel",
    "conn-desktop",
    "conn-orbit",
    "conn-state",
    "web_bridge",
    "web-bridge",
    "mcp",
    "conn-nodes",
    "nodes-",
];

fn metadata() -> &'static Value {
    static METADATA: OnceLock<Value> = OnceLock::new();
    METADATA.get_or_init(load_metadata)
}

fn load_metadata() -> Value {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--locked",
            "--offline",
            "--manifest-path",
            manifest,
        ])
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("metadata json")
}

/// The resolved normal-dependency closure of `root`: name -> whether it is workspace-local.
fn production_closure(root: &str) -> BTreeMap<String, bool> {
    let metadata = metadata();
    let packages: BTreeMap<&str, (&str, bool)> = metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|p| {
            (
                p["id"].as_str().expect("id"),
                (p["name"].as_str().expect("name"), p["source"].is_null()),
            )
        })
        .collect();
    let nodes: BTreeMap<&str, &Value> = metadata["resolve"]["nodes"]
        .as_array()
        .expect("resolve nodes")
        .iter()
        .map(|n| (n["id"].as_str().expect("node id"), n))
        .collect();
    let root = packages
        .iter()
        .find(|(_, (name, _))| *name == root)
        .map(|(id, _)| *id)
        .expect("root package in the workspace");

    let mut seen = BTreeSet::from([root]);
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let node = nodes.get(id).expect("node for package");
        for dep in node["deps"].as_array().into_iter().flatten() {
            let normal = dep["dep_kinds"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|kind| kind["kind"].is_null());
            let pkg = dep["pkg"].as_str().expect("dep pkg");
            if normal && seen.insert(pkg) {
                stack.push(pkg);
            }
        }
    }
    seen.into_iter()
        .map(|id| {
            let (name, local) = packages[id];
            (name.to_owned(), local)
        })
        .collect()
}

#[test]
fn the_host_links_no_gpui_commander_bridge_mcp_or_nodes_crate() {
    let closure = production_closure("conn-cef-host");
    assert!(
        closure.contains_key("conn-web"),
        "the walk reached conn-web"
    );
    assert!(
        closure.contains_key("conn-web-proto"),
        "the walk reached conn-web-proto"
    );
    let denied: Vec<&String> = closure
        .keys()
        .filter(|name| DENIED_FRAGMENTS.iter().any(|f| name.contains(f)))
        .collect();
    assert!(
        denied.is_empty(),
        "denied crates in conn-cef-host's production graph: {denied:?}"
    );
}

#[test]
fn the_host_links_only_allowed_workspace_crates() {
    let closure = production_closure("conn-cef-host");
    let local: Vec<&String> = closure
        .iter()
        .filter(|(_, local)| **local)
        .map(|(name, _)| name)
        .filter(|name| !LOCAL_ALLOW_LIST.contains(&name.as_str()))
        .collect();
    assert!(
        local.is_empty(),
        "workspace crates outside the allow-list in conn-cef-host's production graph: {local:?}"
    );
}

#[test]
fn the_walk_catches_denied_crates_where_they_are() {
    // Guards the walk itself: Commander's own graph does contain GPUI, conn-client and MCP.
    let commander = production_closure("conn-app");
    for expected in [
        "gpui-kit",
        "conn-client",
        "conn-panel-browser",
        "conn-mcp-client",
    ] {
        assert!(
            commander.contains_key(expected),
            "the walk misses {expected} in conn-app's graph"
        );
        assert!(
            DENIED_FRAGMENTS.iter().any(|f| expected.contains(f)),
            "{expected} is denied"
        );
    }
}
