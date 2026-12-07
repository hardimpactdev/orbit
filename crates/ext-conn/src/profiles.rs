//! The six profile operations. HTTP routes and MCP tools both run them, so one rule lives in one place.
//!
//! A profile is a named settings document that the nodes bound to it share. A caller is the node it acts as; it reads
//! and writes the profile it is bound to through `conn:me`, and any profile by id or name.

use chrono::{SecondsFormat, Utc};
use orbit_extension::{Caller, Refusal};
use serde_json::{Map, Value, json};

use crate::sections;
use crate::store::{self, Profile};
use crate::validation::Validator;

type Result<T> = std::result::Result<T, Refusal>;

/// The longest profile name.
const NAME_MAX_CHARS: usize = 100;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// 403 `peer.identity_unknown`: the Gateway knows no node at the caller's address.
pub(crate) fn unknown_caller() -> Refusal {
    Refusal::new(
        403,
        "peer.identity_unknown",
        "Active WireGuard peer identity required.",
    )
}

fn not_found(key: &str) -> Refusal {
    Refusal::new(404, "not_found", format!("no Conn profile {key}"))
}

/// A profile as lists show it.
fn summary(p: &Profile) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "settings_version": p.version,
        "updated_at": p.updated_at,
    })
}

/// The profile's settings document with the version and writer of each section. `updated_by` is the node that last
/// wrote a section, or null once that node is gone.
async fn settings(p: Profile) -> Result<Value> {
    let mut written = Map::new();
    for (name, meta) in p.sections {
        let by = match meta["updated_by"].as_str() {
            Some(node) if store::exists(crate::validation::Table::Nodes, node).await? => {
                json!(node)
            }
            _ => Value::Null,
        };
        written.insert(
            name,
            json!({"version": meta["version"], "updated_at": meta["updated_at"], "updated_by": by}),
        );
    }
    Ok(json!({
        "profile_id": p.id,
        "version": p.version,
        "settings": p.settings,
        "sections": written,
        "updated_at": p.updated_at,
    }))
}

async fn caller_view(node: &str) -> Result<Value> {
    let profile = match store::binding(node).await? {
        Some(id) => store::by_id(id).await?.as_ref().map(summary),
        None => None,
    };
    Ok(json!({ "data": {"name": node, "profile": profile} }))
}

/// `conn:me`: the calling node and the profile it is bound to (null before it binds).
pub(crate) async fn me(caller: Option<&Caller>) -> Result<Value> {
    caller_view(caller.ok_or_else(unknown_caller)?.node()).await
}

/// `conn:me:profile`: binds the calling node to one profile, `{"profile_id": <id>}`, replacing any earlier binding.
pub(crate) async fn bind(caller: Option<&Caller>, body: &Value) -> Result<Value> {
    let node = caller.ok_or_else(unknown_caller)?.node();
    let mut v = Validator::default();
    let id = match body.get("profile_id") {
        Some(id) if id.is_i64() => id.as_i64(),
        None | Some(Value::Null) => {
            v.fail("profile_id", "The profile_id field is required.");
            None
        }
        Some(_) => {
            v.fail("profile_id", "The profile_id field must be an integer.");
            None
        }
    };
    v.finish()?;
    let id = id.unwrap_or_default();
    store::transaction(async || {
        if store::by_id(id).await?.is_none() {
            let mut v = Validator::default();
            v.fail("profile_id", "The selected profile_id is invalid.");
            v.finish()?;
        }
        store::bind(node, id, &now()).await
    })
    .await?;
    // TODO(events): renew the node's profile event credential here once the events workstream exposes its hook.
    caller_view(node).await
}

/// `conn:profile:list`: every profile, by name.
pub(crate) async fn list() -> Result<Value> {
    let profiles: Vec<Value> = store::list().await?.iter().map(summary).collect();
    Ok(json!({ "data": profiles }))
}

/// `conn:profile:create`: a new profile, `{"name": "..."}`, with an empty workspace list at version 1.
pub(crate) async fn create(body: &Value) -> Result<Value> {
    let mut v = Validator::default();
    let name = if let Some(fields) = body.as_object() {
        v.required_string("", fields, "name", NAME_MAX_CHARS)
            .map(str::to_owned)
    } else {
        v.fail("name", "The name field is required.");
        None
    };
    v.finish()?;
    let name = name.unwrap_or_default();
    let id = store::transaction(async || {
        if store::name_taken(&name).await? {
            let mut v = Validator::default();
            v.fail("name", "The name has already been taken.");
            v.finish()?;
        }
        store::insert(&name, &sections::initial(), &now()).await
    })
    .await?;
    let profile = store::by_id(id).await?.ok_or_else(|| not_found(&name))?;
    Ok(json!({ "data": summary(&profile) }))
}

/// `conn:profile:settings:show`: the profile's settings document, by id or name.
pub(crate) async fn show(key: &str) -> Result<Value> {
    let profile = store::find(key).await?.ok_or_else(|| not_found(key))?;
    Ok(json!({ "data": settings(profile).await? }))
}

/// One section a patch changes.
struct Change {
    name: String,
    version: i64,
    value: Value,
}

/// Reads and checks a patch body: `{"sections": {"<section>": {"version": <read>, "value": <value or null>}}}`.
async fn changes(body: &Value) -> Result<Vec<Change>> {
    let mut v = Validator::default();
    let Some(sent) = body.get("sections").and_then(Value::as_object) else {
        v.fail(
            "sections",
            "The sections field must be an object of sections.",
        );
        v.finish()?;
        return Ok(Vec::new());
    };
    let unknown: Vec<&str> = sent
        .keys()
        .map(String::as_str)
        .filter(|s| !sections::is_known(s))
        .collect();
    if !unknown.is_empty() {
        v.fail(
            "sections",
            format!(
                "Unknown section: {}. A section is workspaces, appearance, attachedThreads, sidebarHiddenThreads, panels, or devices.<type>.",
                unknown.join(", ")
            ),
        );
    } else if sent.is_empty() {
        v.fail("sections", "The sections field must have at least 1 item.");
    }
    v.finish()?;
    let mut found = Vec::new();
    for (name, change) in sent {
        let path = format!("sections.{name}");
        let Some(change) = v.object(&path, change, &["version", "value"]) else {
            continue;
        };
        let version = match change.get("version") {
            Some(n) if n.is_i64() && n.as_i64().is_some_and(|n| n >= 0) => n.as_i64(),
            None | Some(Value::Null) => {
                v.fail(
                    format!("{path}.version"),
                    format!("The {path}.version field is required."),
                );
                None
            }
            Some(_) => {
                v.fail(
                    format!("{path}.version"),
                    format!("The {path}.version field must be an integer of at least 0."),
                );
                None
            }
        };
        let Some(value) = change.get("value") else {
            v.fail(
                format!("{path}.value"),
                format!("The {path}.value field must be present."),
            );
            continue;
        };
        sections::check(&mut v, name, &format!("{path}.value"), value);
        if let Some(version) = version {
            found.push(Change {
                name: name.clone(),
                version,
                value: value.clone(),
            });
        }
    }
    let devices = sent
        .keys()
        .filter(|s| sections::device_type(s).is_some())
        .count();
    if devices > sections::MAX_DEVICE_TYPES {
        v.fail(
            "sections",
            format!(
                "A request changes at most {} device types.",
                sections::MAX_DEVICE_TYPES
            ),
        );
    }
    let lookups = v.take_lookups();
    v.finish()?;
    let mut v = Validator::default();
    for lookup in lookups {
        if !store::exists(lookup.table, &lookup.value).await? {
            let path = lookup.path;
            v.fail(&path, format!("The selected {path} is invalid."));
        }
    }
    v.finish()?;
    Ok(found)
}

/// `conn:profile:settings:patch`: changes the sections the client sends, each with the version of it the client read.
/// One section at another version refuses the whole request with 409 `conn.settings_version_conflict`, so a phone's
/// font change never conflicts with a Mac's theme change, but two edits of the same section do. All or none: each
/// written section moves to its next version, and so does the document.
pub(crate) async fn patch(caller: Option<&Caller>, key: &str, body: &Value) -> Result<Value> {
    let node = caller.ok_or_else(unknown_caller)?.node().to_owned();
    if store::find(key).await?.is_none() {
        return Err(not_found(key));
    }
    let changes = changes(body).await?;
    let saved = store::transaction(async || {
        let mut profile = store::find(key).await?.ok_or_else(|| not_found(key))?;
        apply(&mut profile, &node, changes, &now())?;
        store::save(&profile).await?;
        Ok(profile)
    })
    .await?;
    // TODO(events): publish the committed version ({profile_id, version}) to the nodes bound to this profile through
    // the events workstream's hook once it exists.
    Ok(json!({ "data": settings(saved).await? }))
}

/// Applies checked changes to a profile, or refuses them all: a stale section version is a conflict, and a document
/// that grows past a limit is refused.
fn apply(profile: &mut Profile, node: &str, changes: Vec<Change>, now: &str) -> Result<()> {
    let current: Vec<i64> = changes
        .iter()
        .map(|c| {
            profile
                .sections
                .get(&c.name)
                .and_then(|m| m["version"].as_i64())
                .unwrap_or(0)
        })
        .collect();
    let stale: Vec<&str> = changes
        .iter()
        .zip(&current)
        .filter(|(c, now)| **now != c.version)
        .map(|(c, _)| c.name.as_str())
        .collect();
    if !stale.is_empty() {
        let versions: Map<String, Value> = changes
            .iter()
            .zip(&current)
            .map(|(c, now)| (c.name.clone(), json!(now)))
            .collect();
        return Err(Refusal::conflict(
            "conn.settings_version_conflict",
            format!(
                "These sections changed since the versions you sent: {}. Read them again and retry.",
                stale.join(", ")
            ),
        )
        .with_details(json!({"current_version": profile.version, "sections": versions})));
    }
    let before = profile.settings.clone();
    for (change, read) in changes.into_iter().zip(current) {
        // TODO(attached-threads): admit a new attachedThreads entry only when its environment exists and the caller
        // may see it, and leave out entries of environments that are gone, once the Gateway records each Instance's
        // Conn Server (conn_environments) and node access grants.
        sections::with(
            &mut profile.settings,
            &change.name,
            sections::stored(&change.name, change.value),
        );
        profile.sections.insert(
            change.name,
            json!({"version": read + 1, "updated_at": now, "updated_by": node}),
        );
    }
    let mut v = Validator::default();
    sections::check_limits(&mut v, &profile.settings, &before);
    v.finish()?;
    profile.version += 1;
    now.clone_into(&mut profile.updated_at);
    Ok(())
}

#[cfg(test)]
#[path = "profiles_tests.rs"]
mod tests;
