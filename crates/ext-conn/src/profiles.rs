//! The six profile operations, shared by HTTP and MCP through the API router.
//!
//! A profile is a named settings document that the nodes bound to it share: one user's devices. A caller is the node
//! it acts as. Gateway admins create, list and bind profiles and read and write any of them. Any other device reads
//! `conn:me` and reads and writes only the profile it is bound to. Node grants still decide, per device, which Conn
//! servers and threads a profile shows: `attachedThreads` lists only threads on servers the caller has a direct grant
//! to.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{SecondsFormat, Utc};
use orbit_extension::{
    ConnEnvironmentAccess, Host, Refusal,
    live::{self, Audience, LiveEvent, RecordId},
};
use orbit_hub_shared_operations::{BoundProfile, ConnMe, conn_me};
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

fn admin_required(what: &str) -> Refusal {
    Refusal::new(
        403,
        "node_access.required",
        format!("Only a Gateway admin may {what}."),
    )
}

/// The calling node and whether it holds Gateway authority.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Viewer<'a> {
    pub(crate) node: &'a str,
    pub(crate) admin: bool,
}

impl Viewer<'_> {
    fn require_admin(&self, what: &str) -> Result<()> {
        if self.admin {
            Ok(())
        } else {
            Err(admin_required(what))
        }
    }

    /// The profile a path names, when the viewer may use it. A device that is not a Gateway admin reaches only the
    /// profile it is bound to; any other key, an unknown one included, is refused the same way so it reveals nothing.
    async fn profile(&self, key: &str) -> Result<Profile> {
        let found = store::find(key).await?;
        if self.admin {
            return found.ok_or_else(|| not_found(key));
        }
        match (found, store::binding(self.node).await?) {
            (Some(profile), Some(bound)) if profile.id == bound => Ok(profile),
            _ => Err(admin_required(
                "use a Conn profile this node is not bound to",
            )),
        }
    }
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

/// The profile's settings document as `node` sees it, with the version and writer of each section. `updated_by` is the
/// node that last wrote a section, or null once that node is gone. `attachedThreads` keeps only threads on servers
/// `node` has a direct grant to, so a device sharing a profile never learns of threads it cannot open.
async fn settings(host: &dyn Host, node: &str, mut p: Profile) -> Result<Value> {
    if let Some(threads) = p
        .settings
        .get_mut(sections::ATTACHED_THREADS)
        .and_then(thread_entries_mut)
    {
        let access = environment_access(host, threads, Some(node)).await?;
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

/// `node` and the profile it is bound to, as `conn:me` defines its answer, `{"data": ConnMe}`.
async fn caller_view(node: &str) -> Result<Value> {
    let profile = match store::binding(node).await? {
        Some(id) => store::by_id(id).await?.map(|p| BoundProfile {
            id: p.id,
            name: p.name,
            settings_version: p.version,
            updated_at: p.updated_at,
        }),
        None => None,
    };
    Ok(conn_me::to_body(&ConnMe {
        name: node.to_owned(),
        profile,
    }))
}

/// `conn:me`: the calling node and the profile it is bound to (null before it binds).
pub(crate) async fn me(node: &str) -> Result<Value> {
    caller_view(node).await
}

/// `conn:me:profile`: binds a node to one profile, `{"profile_id": <id>, "node": <name>}`, replacing any earlier
/// binding, and answers what `conn:me` reads for that node. `node` defaults to the caller. Only a Gateway admin binds:
/// a device may only confirm the binding it has.
pub(crate) async fn bind(host: &dyn Host, viewer: Viewer<'_>, body: &Value) -> Result<Value> {
    let mut v = Validator::default();
    let node = match body.get("node") {
        None | Some(Value::Null) => Some(viewer.node.to_owned()),
        Some(Value::String(node)) if !node.is_empty() => Some(node.clone()),
        Some(_) => {
            v.fail("node", "The node field must be a node name.");
            None
        }
    };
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
    let node = node.unwrap_or_default();
    if !viewer.admin {
        if node != viewer.node {
            return Err(admin_required("bind another node to a Conn profile"));
        }
        if store::binding(&node).await? != Some(id) {
            return Err(admin_required("bind a node to a Conn profile"));
        }
    } else if node != viewer.node && host.node(&node).await?.is_none() {
        let mut v = Validator::default();
        v.fail("node", "The selected node is invalid.");
        v.finish()?;
    }
    store::transaction(async {
        if store::by_id(id).await?.is_none() {
            let mut v = Validator::default();
            v.fail("profile_id", "The selected profile_id is invalid.");
            v.finish()?;
        }
        store::bind(&node, id, &now()).await
    })
    .await?;
    caller_view(&node).await
}

/// `conn:profile:list`: every profile, by name. Gateway admins only.
pub(crate) async fn list(viewer: Viewer<'_>) -> Result<Value> {
    viewer.require_admin("list Conn profiles")?;
    let profiles: Vec<Value> = store::list().await?.iter().map(summary).collect();
    Ok(json!({ "data": profiles }))
}

/// `conn:profile:create`: a new profile, `{"name": "..."}`, with an empty workspace list at version 1. Gateway admins
/// only.
pub(crate) async fn create(viewer: Viewer<'_>, body: &Value) -> Result<Value> {
    viewer.require_admin("create Conn profiles")?;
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
    let id = store::transaction(async {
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
pub(crate) async fn show(host: &dyn Host, viewer: Viewer<'_>, key: &str) -> Result<Value> {
    let profile = viewer.profile(key).await?;
    Ok(json!({ "data": settings(host, viewer.node, profile).await? }))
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
pub(crate) async fn patch(
    host: &dyn Host,
    viewer: Viewer<'_>,
    key: &str,
    body: &Value,
) -> Result<Value> {
    let node = viewer.node;
    store::transaction(async {
        let mut profile = viewer.profile(key).await?;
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
        Ok(json!({ "data": settings(host, node, profile).await? }))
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
            Reference::ProjectId { slug } => match lookup.value.parse::<i64>() {
                Ok(id) => {
                    sections::is_source_project(host.project_by_id(id).await?.as_ref(), &slug)
                }
                Err(_) => false,
            },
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
/// Stored entries the device cannot see were never shown to it, so it cannot have meant to remove them: they stay.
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
    let sent: BTreeSet<(String, String)> = threads
        .iter()
        .filter_map(thread_key)
        .map(|(e, t)| (e.to_owned(), t.to_owned()))
        .collect();
    let hidden: Vec<Value> = stored
        .and_then(|section| section.get("threads"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| {
            thread_key(entry).is_some_and(|(e, t)| !sent.contains(&(e.to_owned(), t.to_owned())))
        })
        .cloned()
        .collect();
    let hidden_access = environment_access(host, &hidden, Some(node)).await?;
    threads.extend(hidden.into_iter().filter(|entry| {
        thread_key(entry)
            .is_some_and(|(id, _)| hidden_access.get(id) == Some(&ConnEnvironmentAccess::Denied))
    }));
    Ok(())
}
