//! The six profile operations, shared by HTTP and MCP through the API router.
//!
//! A profile is a named settings document that the nodes bound to it share. A caller is the node it acts as; it reads
//! and writes the profile it is bound to through `conn:me`, and any profile by id or name.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{SecondsFormat, Utc};
use orbit_extension::{
    ConnEnvironmentAccess, Host, Refusal,
    live::{self, Audience, LiveEvent, RecordId},
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::sections;
use crate::store::{self, Profile};
use crate::validation::{Lookup, Reference, Validator};

type Result<T> = std::result::Result<T, Refusal>;

/// The longest profile name.
const NAME_MAX_CHARS: usize = 100;

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, false)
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
async fn settings(host: &dyn Host, mut p: Profile) -> Result<Value> {
    if let Some(threads) = p
        .settings
        .get_mut(sections::ATTACHED_THREADS)
        .and_then(thread_entries_mut)
    {
        let access = environment_access(host, threads, None).await?;
        threads.retain(|entry| {
            thread_key(entry)
                .is_some_and(|(id, _)| access.get(id) == Some(&ConnEnvironmentAccess::Allowed))
        });
    }
    let mut written = Map::new();
    for (name, meta) in p.sections {
        let by = match meta["updated_by"].as_str() {
            Some(node) if host.node(node).await?.is_some() => {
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
pub(crate) async fn me(node: &str) -> Result<Value> {
    caller_view(node).await
}

/// `conn:me:profile`: binds the calling node to one profile, `{"profile_id": <id>}`, replacing any earlier binding.
pub(crate) async fn bind(node: &str, body: &Value) -> Result<Value> {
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
pub(crate) async fn show(host: &dyn Host, key: &str) -> Result<Value> {
    let profile = store::find(key).await?.ok_or_else(|| not_found(key))?;
    Ok(json!({ "data": settings(host, profile).await? }))
}

/// One section a patch changes.
struct Change {
    name: String,
    version: i64,
    value: Value,
}

/// Reads and checks a patch body: `{"sections": {"<section>": {"version": <read>, "value": <value or null>}}}`.
fn changes(body: &Value) -> Result<(Vec<Change>, Vec<Lookup>)> {
    let mut v = Validator::default();
    let Some(sent) = body.get("sections").and_then(Value::as_object) else {
        v.fail(
            "sections",
            "The sections field must be an object of sections.",
        );
        v.finish()?;
        return Ok((Vec::new(), Vec::new()));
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
    v.finish()?;
    Ok((found, v.take_lookups()))
}

pub(crate) const PROFILE_UPDATED: &str = "conn.profile.updated";

#[derive(Serialize)]
struct ProfileUpdated {
    profile_id: i64,
    version: i64,
}

/// `conn:profile:settings:patch`: changes the sections the client sends, each with the version of it the client read.
/// One section at another version refuses the whole request with 409 `conn.settings_version_conflict`, so a phone's
/// font change never conflicts with a Mac's theme change, but two edits of the same section do. All or none: each
/// written section moves to its next version, and so does the document.
pub(crate) async fn patch(host: &dyn Host, node: &str, key: &str, body: &Value) -> Result<Value> {
    store::transaction(async || {
        let mut profile = store::find(key).await?.ok_or_else(|| not_found(key))?;
        let (changes, lookups) = changes(body)?;
        apply(host, &mut profile, node, changes, lookups, &now()).await?;
        store::save(&profile).await?;
        live::publish(LiveEvent {
            kind: PROFILE_UPDATED,
            id: RecordId::Number(profile.id),
            audience: Audience::Profile(profile.id),
            data: ProfileUpdated {
                profile_id: profile.id,
                version: profile.version,
            },
        })
        .await?;
        Ok(json!({ "data": settings(host, profile).await? }))
    })
    .await
}

/// Checks all versions before applying the changes in the same transaction.
async fn apply(
    host: &dyn Host,
    profile: &mut Profile,
    node: &str,
    changes: Vec<Change>,
    lookups: Vec<Lookup>,
    now: &str,
) -> Result<()> {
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
    check_lookups(host, node, lookups).await?;
    let before = profile.settings.clone();
    for (mut change, read) in changes.into_iter().zip(current) {
        if change.name == sections::ATTACHED_THREADS
            && let Some(entries) = thread_entries_mut(&mut change.value)
        {
            admit_threads(host, node, before.get(sections::ATTACHED_THREADS), entries).await?;
        }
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

async fn check_lookups(host: &dyn Host, node: &str, lookups: Vec<Lookup>) -> Result<()> {
    let mut validator = Validator::default();
    for lookup in lookups {
        let valid = match lookup.reference {
            Reference::Project => host.project(&lookup.value).await?.is_some(),
            Reference::Node => host.node(&lookup.value).await?.is_some(),
            Reference::Environment => {
                host.conn_environment_access(&lookup.value, Some(node))
                    .await?
                    == ConnEnvironmentAccess::Allowed
            }
        };
        if !valid {
            validator.fail(
                &lookup.path,
                format!("The selected {} is invalid.", lookup.path),
            );
        }
    }
    validator.finish()
}

fn thread_entries_mut(section: &mut Value) -> Option<&mut Vec<Value>> {
    section.get_mut("threads")?.as_array_mut()
}

fn thread_key(entry: &Value) -> Option<(&str, &str)> {
    Some((
        entry.get("environmentId")?.as_str()?,
        entry.get("threadId")?.as_str()?,
    ))
}

async fn environment_access(
    host: &dyn Host,
    threads: &[Value],
    consumer: Option<&str>,
) -> Result<BTreeMap<String, ConnEnvironmentAccess>> {
    let ids: BTreeSet<_> = threads
        .iter()
        .filter_map(thread_key)
        .map(|(id, _)| id)
        .collect();
    let mut access = BTreeMap::new();
    for id in ids {
        access.insert(
            id.to_owned(),
            host.conn_environment_access(id, consumer).await?,
        );
    }
    Ok(access)
}

/// Existing entries may survive a device's merge even if that device cannot itself connect to them.
/// New entries need a direct grant to the server's node, and carried entries whose server is gone are dropped.
async fn admit_threads(
    host: &dyn Host,
    node: &str,
    stored: Option<&Value>,
    threads: &mut Vec<Value>,
) -> Result<()> {
    let carried: BTreeSet<_> = stored
        .and_then(|section| section.get("threads"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(thread_key)
        .collect();
    let access = environment_access(host, threads, Some(node)).await?;
    let mut validator = Validator::default();
    for (index, entry) in threads.iter().enumerate() {
        if let Some(key @ (id, _)) = thread_key(entry)
            && !carried.contains(&key)
            && access.get(id) != Some(&ConnEnvironmentAccess::Allowed)
        {
            validator.fail(
                format!("sections.attachedThreads.value.threads.{index}.environmentId"),
                "The environment is not a Conn environment you may see.",
            );
        }
    }
    validator.finish()?;
    threads.retain(|entry| {
        thread_key(entry)
            .is_some_and(|(id, _)| access.get(id) != Some(&ConnEnvironmentAccess::Missing))
    });
    Ok(())
}
