//! The host's production dependency graph stays small and Commander-free.
//!
//! Walks the dependency graph from `conn-cef-host` through normal (non-dev) dependencies on every
//! target, and fails when any package on the way is
//! GPUI, a Commander or web-panel crate, MCP or Nodes, or when a workspace-local crate other than
//! the allowed three appears.
//!
//! The walk needs no downloaded crates: workspace members expand through `cargo metadata
//! --no-deps` and everything else through `Cargo.lock`.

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

/// Workspace metadata without the resolve graph.
///
/// `--no-deps` reads only the workspace manifests, so it needs no downloaded crates, and it lists
/// every direct dependency on every target with its kind. A resolved graph would be filtered by
/// the platform and would need the packages of every platform in the offline cache.
fn load_metadata() -> Value {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let output = Command::new(cargo)
        .args([
            "metadata",
            "--no-deps",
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

/// One `[[package]]` entry of `Cargo.lock`.
struct LockPackage {
    name: String,
    version: String,
    local: bool,
    dependencies: Vec<String>,
}

/// The lockfile's packages. It records the normal and build dependencies of every package on
/// every target, and never any dev-dependency of a registry or git package.
fn lock_packages() -> &'static [LockPackage] {
    static LOCK: OnceLock<Vec<LockPackage>> = OnceLock::new();
    LOCK.get_or_init(|| {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
        let text = std::fs::read_to_string(path).expect("read Cargo.lock");
        parse_lock(&text)
    })
}

fn parse_lock(text: &str) -> Vec<LockPackage> {
    fn quoted(line: &str) -> Option<&str> {
        line.trim()
            .trim_end_matches(',')
            .strip_prefix('"')?
            .strip_suffix('"')
    }

    let mut packages: Vec<LockPackage> = Vec::new();
    let mut in_dependencies = false;
    for line in text.lines() {
        if line == "[[package]]" {
            in_dependencies = false;
            packages.push(LockPackage {
                name: String::new(),
                version: String::new(),
                local: true,
                dependencies: Vec::new(),
            });
        } else if let Some(package) = packages.last_mut() {
            if in_dependencies {
                if line.trim() == "]" {
                    in_dependencies = false;
                } else if let Some(entry) = quoted(line) {
                    package.dependencies.push(entry.to_owned());
                }
            } else if let Some(value) = line.strip_prefix("name = ") {
                package.name = quoted(value).expect("quoted name").to_owned();
            } else if let Some(value) = line.strip_prefix("version = ") {
                package.version = quoted(value).expect("quoted version").to_owned();
            } else if line.starts_with("source = ") {
                package.local = false;
            } else if line == "dependencies = [" {
                in_dependencies = true;
            }
        }
    }
    packages
}

/// The lockfile entries a dependency string names: `name`, `name version` or
/// `name version (source)`. A bare name matches every locked version of that package.
fn lock_matches(packages: &[LockPackage], entry: &str) -> Vec<usize> {
    let mut parts = entry.split(' ');
    let name = parts.next().unwrap_or_default();
    let version = parts.next();
    packages
        .iter()
        .enumerate()
        .filter(|(_, p)| p.name == name && version.is_none_or(|v| p.version == v))
        .map(|(index, _)| index)
        .collect()
}

/// The normal-dependency closure of `root` on every target: name -> whether it is
/// workspace-local.
///
/// Workspace members expand through the manifests' direct normal dependencies, target-gated ones
/// included. Everything else expands through `Cargo.lock`, which also lists build dependencies,
/// so the closure can only be larger than the linked graph, never smaller.
fn production_closure(root: &str) -> BTreeMap<String, bool> {
    let members: BTreeMap<&str, &Value> = metadata()["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|p| (p["name"].as_str().expect("name"), p))
        .collect();
    assert!(
        members.contains_key(root),
        "root package in the workspace: {root}"
    );
    let lock = lock_packages();

    let mut closure: BTreeMap<String, bool> = BTreeMap::new();
    let mut visited_members: BTreeSet<&str> = BTreeSet::new();
    let mut visited_locked: BTreeSet<usize> = BTreeSet::new();
    let mut members_todo = vec![root];
    let mut locked_todo: Vec<usize> = Vec::new();

    loop {
        if let Some(name) = members_todo.pop() {
            if !visited_members.insert(name) {
                continue;
            }
            closure.insert(name.to_owned(), true);
            for dep in members[name]["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|dep| dep["kind"].is_null())
            {
                // `name` is the package name; `rename` is only the local alias.
                let dep_name = dep["name"].as_str().expect("dep name");
                if members.contains_key(dep_name) {
                    members_todo.push(dep_name);
                } else {
                    locked_todo.extend(lock_matches(lock, dep_name));
                }
            }
        } else if let Some(index) = locked_todo.pop() {
            if !visited_locked.insert(index) {
                continue;
            }
            let package = &lock[index];
            if let Some((member, _)) = members.get_key_value(package.name.as_str()) {
                members_todo.push(member);
                continue;
            }
            closure
                .entry(package.name.clone())
                .and_modify(|local| *local |= package.local)
                .or_insert(package.local);
            for entry in &package.dependencies {
                locked_todo.extend(lock_matches(lock, entry));
            }
        } else {
            break;
        }
    }
    closure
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
