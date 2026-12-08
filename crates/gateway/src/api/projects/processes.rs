//! Project process routes: a Project's named process specs, found by name.
//!
//! Rules are ported from the running Orbit: its request, specification, JSON inspector and
//! actions for these records. Environment values are
//! secrets: answers show them as `[REDACTED]`, and an update that sends `[REDACTED]` for a
//! key keeps the stored value.

use std::fmt;

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{find_project, rules::Errors};
use crate::{
    api::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit},
    db::projects::{self as pdb, ProjectProcess},
    presets::{self, VITE},
};

pub const REDACTED: &str = "[REDACTED]";

const PRODUCTION: &str = "production";
const DEVELOPMENT: &str = "development";

const SPEC_KEYS: &[&str] = &[
    "runtime",
    "command",
    "image",
    "working_directory",
    "environment",
    "ports",
    "volumes",
    "restart_policy",
    "keep_alive",
    "restart_on_deploy",
    "health_check",
    "environment_file",
    "required_mount_paths",
    "preset",
    "preset_version",
];

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "project:process:list",
        "/projects/{project}/processes",
        list,
    );
    route.post(
        "project:process:create",
        "/projects/{project}/processes",
        create,
    );
    route.get(
        "project:process:show",
        "/projects/{project}/processes/{process}",
        show,
    );
    route.put(
        "project:process:update",
        "/projects/{project}/processes/{process}",
        update,
    );
    route.delete(
        "project:process:destroy",
        "/projects/{project}/processes/{process}",
        destroy,
    );
}

/// The project process as the API shows it; `with_command: false` leaves the command out (lists).
fn view(d: ProjectProcess, with_command: bool) -> Value {
    let mut spec = d.spec;
    if let Some(Value::Object(env)) = spec.get_mut("environment") {
        for v in env.values_mut() {
            *v = json!(REDACTED);
        }
    }
    if !with_command {
        spec.remove("command");
    }
    json!({
        "id": d.id,
        "project_id": d.project_id,
        "name": d.name,
        "environments": d.environments,
        "spec": spec,
    })
}

/// The Project process the path names by the `id` the list answers (Orbit binds the route to the id).
async fn find_process(project_id: i64, id: &str) -> ApiResult<ProjectProcess> {
    pdb::find_project_process(project_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project process {id} not found")))
}

// ---- body ----

/// A JSON value whose objects have no duplicate member names.
pub struct StrictValue(pub Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(StrictValue)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(StrictValue(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let StrictValue(v) = map.next_value()?;
            if out.insert(key, v).is_some() {
                return Err(serde::de::Error::custom(
                    "the request body contains duplicate object keys",
                ));
            }
        }
        Ok(Value::Object(out))
    }
}

/// The checked body: the top level and the spec name only known members.
struct Body {
    name: Option<Value>,
    environments: Option<Value>,
    /// The spec as sent. Its environment values are secrets.
    spec: Option<Map<String, Value>>,
}

fn parse_body(v: Value, write: SpecWrite) -> ApiResult<Body> {
    let Value::Object(mut top) = v else {
        return Err(ApiError::validation(
            "body",
            "the request body must be a JSON object",
        ));
    };
    if top
        .keys()
        .any(|k| !["name", "environments", "spec"].contains(&k.as_str()))
    {
        return Err(ApiError::validation(
            "body",
            "the top-level object contains unsupported keys",
        ));
    }
    if let Some(spec) = top.get("spec")
        && let Some(field) = redacted_spec_fields(spec, write).into_iter().next()
    {
        return Err(ApiError::validation(
            &field,
            "redacted values cannot be submitted; send only the fields you want to change",
        ));
    }
    let spec = match top.remove("spec") {
        None => None,
        Some(Value::Object(spec)) => {
            if spec.keys().any(|k| !SPEC_KEYS.contains(&k.as_str())) {
                return Err(ApiError::validation(
                    "spec",
                    "the process specification object contains unsupported keys",
                ));
            }
            if let Some(Value::Array(volumes)) = spec.get("volumes") {
                for v in volumes {
                    let Value::Object(v) = v else {
                        return Err(ApiError::validation(
                            "spec.volumes",
                            "each process volume must be a JSON object",
                        ));
                    };
                    if v.keys()
                        .any(|k| !["source", "target", "read_only"].contains(&k.as_str()))
                    {
                        return Err(ApiError::validation(
                            "spec.volumes",
                            "the process volume object contains unsupported keys",
                        ));
                    }
                }
            }
            Some(spec)
        }
        Some(_) => return Err(ApiError::validation("spec", "must be a JSON object")),
    };
    Ok(Body {
        name: top.remove("name"),
        environments: top.remove("environments"),
        spec,
    })
}

/// Applies sent members, starting from an empty spec on create or when the runtime changes.
fn merge_spec(
    stored: Option<&Map<String, Value>>,
    changes: &Map<String, Value>,
) -> Map<String, Value> {
    let runtime = changes.get("runtime");
    let mut spec = match stored {
        Some(s) if runtime.is_none() || runtime == s.get("runtime") => s.clone(),
        _ => Map::new(),
    };
    for (k, v) in changes {
        let remove = v.is_null()
            && match k.as_str() {
                "command" | "ports" | "volumes" => false,
                "environment" | "required_mount_paths" => stored.is_some(),
                _ => true,
            };
        if remove {
            spec.remove(k);
        } else {
            spec.insert(k.clone(), v.clone());
        }
    }
    spec
}

#[derive(Clone, Copy)]
pub(crate) enum SpecWrite {
    Create,
    Update,
}

/// Lists fields with redaction markers. Only an update may preserve existing environment values.
pub(crate) fn redacted_spec_fields(spec: &Value, write: SpecWrite) -> Vec<String> {
    let mut fields = Vec::new();
    collect_redacted_fields(spec, "spec", write, &mut fields);
    fields
}

fn collect_redacted_fields(v: &Value, path: &str, write: SpecWrite, fields: &mut Vec<String>) {
    match v {
        Value::String(s) if s.contains(REDACTED) => fields.push(path.to_owned()),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_redacted_fields(item, &format!("{path}.{i}"), write, fields);
            }
        }
        Value::Object(map) => {
            for (k, item) in map {
                if matches!(write, SpecWrite::Update)
                    && path == "spec.environment"
                    && item.as_str() == Some(REDACTED)
                {
                    continue;
                }
                collect_redacted_fields(item, &format!("{path}.{k}"), write, fields);
            }
        }
        _ => {}
    }
}

// ---- validation ----

pub(crate) fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// Why a path that breaks [`orbit_proto::is_canonical_path`] is refused.
pub(crate) const CANONICAL_PATH: &str = "must be a canonical absolute path (no empty, . or .. segment, no trailing slash) of at most 4096 bytes without control characters";

pub(crate) fn has_line_break_or_nul(s: &str) -> bool {
    s.contains(['\0', '\r', '\n'])
}

pub(crate) fn valid_env_name(n: &str) -> bool {
    let mut chars = n.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn valid_image(s: &str) -> bool {
    s.len() <= 255
        && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:@-".contains(&b))
}

/// `[ip:]host:container[/tcp|udp]` with ports from 1 to 65535.
fn valid_port(s: &str) -> bool {
    let (mapping, proto) = match s.split_once('/') {
        Some((m, p)) => (m, Some(p)),
        None => (s, None),
    };
    if proto.is_some_and(|p| p != "tcp" && p != "udp") {
        return false;
    }
    let parts: Vec<&str> = mapping.split(':').collect();
    let port = |p: &str| {
        (1..=5).contains(&p.len())
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65_535).contains(&n))
    };
    let ip = |p: &str| {
        let octets: Vec<&str> = p.split('.').collect();
        octets.len() == 4
            && octets
                .iter()
                .all(|o| (1..=3).contains(&o.len()) && o.bytes().all(|b| b.is_ascii_digit()))
    };
    match parts.as_slice() {
        [h, c] => port(h) && port(c),
        [i, h, c] => ip(i) && port(h) && port(c),
        _ => false,
    }
}

fn valid_volume_source(s: &str) -> bool {
    let path_char = |b: u8| b.is_ascii_alphanumeric() || b"._/ -".contains(&b);
    s.len() <= 4096
        && match s.strip_prefix('/') {
            Some(rest) => !rest.is_empty() && rest.bytes().all(path_char),
            None => {
                s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }
        }
}

fn valid_volume_target(s: &str) -> bool {
    s.len() <= 4096
        && s.starts_with('/')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/ -".contains(&b))
}

/// Canonical absolute paths: unique, no `.`/`..`/empty segments, no trailing `/`, no
/// control characters, at most 4096 bytes each and 64 in all.
pub(crate) fn check_mount_paths(e: &mut Errors, field: &str, v: &Value) {
    let Some(paths) = v.as_array().filter(|p| p.len() <= 64) else {
        e.add(field, "must be a list of at most 64 unique absolute paths");
        return;
    };
    let mut seen = Vec::new();
    for p in paths {
        let ok = p.as_str().is_some_and(orbit_proto::is_canonical_path);
        if !ok {
            e.add(
                field,
                "must be canonical absolute paths of at most 4096 bytes without control characters",
            );
            return;
        }
        if seen.contains(&p) {
            e.add(field, "must be unique");
            return;
        }
        seen.push(p);
    }
}

/// Checks a list member: present, an array, within `max` items.
fn list_member<'a>(
    e: &mut Errors,
    spec: &'a Map<String, Value>,
    key: &str,
    max: usize,
) -> Option<&'a [Value]> {
    let v = spec.get(key)?;
    match v.as_array() {
        Some(a) if a.len() <= max => Some(a),
        Some(_) => {
            e.add(
                format!("spec.{key}"),
                format!("must have at most {max} items"),
            );
            None
        }
        None => {
            e.add(format!("spec.{key}"), "must be a list");
            None
        }
    }
}

/// Validates the name, environments and effective spec. `stored` is the stored project process spec
/// before an update; `sent` is the spec as sent.
fn validate(
    name: &Option<Value>,
    environments: &Option<Value>,
    spec: Option<&Map<String, Value>>,
    stored: Option<&Map<String, Value>>,
    sent: Option<&Map<String, Value>>,
) -> Result<(String, Vec<String>), ApiError> {
    let mut e = Errors::default();
    let name = e.required_str("name", name);
    if let Some(n) = name
        && !valid_name(n)
    {
        e.add(
            "name",
            "must be 1 to 63 lowercase letters, digits or inner hyphens",
        );
    }
    let mut envs = Vec::new();
    match environments {
        None => e.add("environments", "is required"),
        Some(Value::Array(items)) if (1..=2).contains(&items.len()) => {
            for v in items {
                match v.as_str() {
                    Some(s) if [PRODUCTION, DEVELOPMENT].contains(&s) => {
                        if envs.iter().any(|x: &String| x == s) {
                            e.add("environments", "must not repeat an environment");
                        }
                        envs.push(s.to_owned());
                    }
                    _ => e.add("environments", "each must be production or development"),
                }
            }
        }
        Some(_) => e.add("environments", "must be a list of 1 or 2 environments"),
    }
    let Some(spec) = spec else {
        e.add("spec", "is required");
        e.finish()?;
        unreachable!("an error was added");
    };
    validate_spec(&mut e, spec, &envs, stored, sent);
    e.finish()?;
    Ok((name.expect("validated").to_owned(), envs))
}

fn validate_spec(
    e: &mut Errors,
    spec: &Map<String, Value>,
    envs: &[String],
    stored: Option<&Map<String, Value>>,
    sent: Option<&Map<String, Value>>,
) {
    let runtime = spec.get("runtime").and_then(Value::as_str);
    let docker = runtime == Some("docker");
    let systemd = runtime == Some("systemd");
    if !docker && !systemd {
        e.add("spec.runtime", "is required and must be systemd or docker");
    }
    let development = envs == [DEVELOPMENT] && systemd;

    match spec.get("command").and_then(Value::as_array) {
        Some(c) if (1..=64).contains(&c.len()) => {
            if !c.iter().all(|a| {
                a.as_str()
                    .is_some_and(|a| a.len() <= 4096 && !has_line_break_or_nul(a))
            }) {
                e.add(
                    "spec.command",
                    "each argument must be a string of at most 4096 characters without line breaks",
                );
            }
        }
        _ => e.add("spec.command", "is required: a list of 1 to 64 arguments"),
    }

    match spec.get("image").filter(|v| !v.is_null()) {
        None if docker => e.add("spec.image", "is required for docker"),
        None => {}
        Some(_) if !docker => e.add("spec.image", "is allowed only for docker"),
        Some(v) if !v.as_str().is_some_and(valid_image) => e.add(
            "spec.image",
            "must be an image reference of at most 255 characters",
        ),
        Some(_) => {}
    }

    if let Some(v) = spec.get("working_directory").filter(|v| !v.is_null())
        && !v.as_str().is_some_and(orbit_proto::is_canonical_path)
    {
        e.add("spec.working_directory", CANONICAL_PATH);
    }
    // A Project process runs in an Instance, and systemd reads the file as root: only the workspace's files
    // (Orbit's `ContainerProcesses::assertWorkspacePath`).
    if let Some(v) = spec.get("environment_file").filter(|v| !v.is_null())
        && !v.as_str().is_some_and(orbit_proto::is_workspace_file)
    {
        e.add(
            "spec.environment_file",
            "must be a canonical path inside /srv/workspace",
        );
    }

    if let Some(env) = spec.get("environment") {
        match env.as_object() {
            Some(env) if env.len() <= 100 => {
                if !env.keys().all(|k| valid_env_name(k)) {
                    e.add("spec.environment", "contains an invalid variable name");
                }
                if !env.values().all(|v| {
                    v.as_str()
                        .is_some_and(|v| v.len() <= 4096 && !has_line_break_or_nul(v))
                }) {
                    e.add(
                        "spec.environment",
                        "each value must be a string of at most 4096 characters without line breaks",
                    );
                }
            }
            Some(_) => e.add("spec.environment", "must have at most 100 variables"),
            None => e.add("spec.environment", "must be a JSON object"),
        }
        if !development && !docker {
            e.add(
                "spec.environment",
                "environment values require docker or a development-only systemd process",
            );
        }
    }

    for key in ["ports", "volumes"] {
        if spec.contains_key(key) && !docker {
            e.add(format!("spec.{key}"), "is allowed only for docker");
        }
    }
    if let Some(ports) = list_member(e, spec, "ports", 100) {
        for (i, p) in ports.iter().enumerate() {
            if !p.as_str().is_some_and(valid_port) {
                e.add(
                    format!("spec.ports.{i}"),
                    "must be [ip:]host:container[/tcp|udp] with ports from 1 to 65535",
                );
            }
        }
    }
    if let Some(volumes) = list_member(e, spec, "volumes", 100) {
        for (i, v) in volumes.iter().enumerate() {
            let v = v.as_object();
            if !v
                .and_then(|v| v.get("source"))
                .and_then(Value::as_str)
                .is_some_and(valid_volume_source)
            {
                e.add(
                    format!("spec.volumes.{i}.source"),
                    "is required: an absolute path or a volume name",
                );
            }
            if !v
                .and_then(|v| v.get("target"))
                .and_then(Value::as_str)
                .is_some_and(valid_volume_target)
            {
                e.add(
                    format!("spec.volumes.{i}.target"),
                    "is required: an absolute path",
                );
            }
            if v.and_then(|v| v.get("read_only"))
                .is_some_and(|r| !r.is_boolean())
            {
                e.add(
                    format!("spec.volumes.{i}.read_only"),
                    "must be true or false",
                );
            }
        }
    }

    if let Some(p) = spec.get("restart_policy").filter(|v| !v.is_null())
        && !p
            .as_str()
            .is_some_and(|p| ["never", "on-failure", "always", "unless-stopped"].contains(&p))
    {
        e.add(
            "spec.restart_policy",
            "must be never, on-failure, always or unless-stopped",
        );
    }
    for key in ["keep_alive", "restart_on_deploy"] {
        if spec
            .get(key)
            .is_some_and(|v| !v.is_null() && !v.is_boolean())
        {
            e.add(format!("spec.{key}"), "must be true, false or null");
        }
    }
    if let Some(h) = spec.get("health_check").filter(|v| !v.is_null()) {
        crate::api::processes::check_health_check(e, "spec.health_check", h);
    }
    if let Some(v) = spec.get("required_mount_paths") {
        check_mount_paths(e, "spec.required_mount_paths", v);
    }
    if spec.contains_key("preset_version") && !spec.contains_key("preset") {
        e.add("spec.preset", "is required with preset_version");
    }
    if let Some(p) = spec.get("preset")
        && !p.as_str().is_some_and(presets::is_known)
    {
        e.add("spec.preset", "must be vite or vp-dev");
    }
    if let Some(v) = spec.get("preset_version")
        && v.as_i64() != Some(1)
    {
        e.add("spec.preset_version", "must be 1");
    }

    for key in [
        "environment_file",
        "required_mount_paths",
        "preset",
        "preset_version",
    ] {
        if spec.contains_key(key) && !development {
            e.add(
                format!("spec.{key}"),
                "is supported only by development-only systemd processes",
            );
        }
    }

    // A systemd command starts with an absolute path. A development-only process may name
    // a program on the container's PATH; the vite preset checks its own command below.
    if systemd && spec.get("preset").and_then(Value::as_str) != Some(VITE) {
        let first = spec
            .get("command")
            .and_then(|c| c.get(0))
            .and_then(Value::as_str);
        let ok = first.is_some_and(|f| {
            f.starts_with('/') || (envs == [DEVELOPMENT] && !f.is_empty() && !f.contains('/'))
        });
        if !ok {
            e.add(
                "spec.command.0",
                "the systemd executable must be an absolute path",
            );
        }
    }

    // A new project process may name a known preset (vite or vp-dev); an edit keeps the preset
    // it has. Omega has no capture step, so a vp-dev process is created like any other.
    let stored_preset = stored.and_then(|s| s.get("preset")).and_then(Value::as_str);
    if spec.contains_key("preset") || stored_preset.is_some() {
        let expected = if stored.is_some() {
            stored_preset
        } else {
            spec.get("preset")
                .and_then(Value::as_str)
                .filter(|p| presets::is_known(p))
        };
        let version = |s: Option<&Map<String, Value>>| {
            s.and_then(|s| s.get("preset_version"))
                .and_then(Value::as_i64)
                .unwrap_or(1)
        };
        let sent_null_version = sent
            .and_then(|s| s.get("preset_version"))
            .is_some_and(Value::is_null);
        let canonical = expected
            .and_then(presets::definition_command)
            .is_some_and(|c| spec.get("command") == Some(&c));
        if !development
            || expected.is_none()
            || spec.get("preset").and_then(Value::as_str) != expected
            || version(Some(spec)) != version(stored)
            || !canonical
            || sent_null_version
        {
            e.add(
                "spec.preset",
                "a preset process (vite or vp-dev) must be a development-only systemd process with the preset's canonical command, and an edit keeps its preset and version",
            );
        }
        if spec
            .get("required_mount_paths")
            .and_then(Value::as_array)
            .is_some_and(|p| !p.is_empty())
        {
            e.add(
                "spec.required_mount_paths",
                "the preset owns this configuration",
            );
        }
    }
}

/// Stores each volume's `read_only` as a boolean, false when omitted.
fn normalize_volumes(spec: &mut Map<String, Value>) {
    if let Some(Value::Array(volumes)) = spec.get_mut("volumes") {
        for v in volumes {
            if let Value::Object(v) = v {
                let ro = v.get("read_only").and_then(Value::as_bool).unwrap_or(false);
                v.insert("read_only".into(), Value::Bool(ro));
            }
        }
    }
}

// ---- handlers ----

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Project processes ordered by name, without their commands.
async fn list(
    Path(project): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let p = find_project(&project).await?;
    let mut processes = pdb::list_project_processes(p.id, after.as_deref(), limit + 1).await?;
    let next = if processes.len() > limit {
        processes.truncate(limit);
        processes.last().map(|d| encode_cursor(&d.name))
    } else {
        None
    };
    let items: Vec<Value> = processes.into_iter().map(|d| view(d, false)).collect();
    Ok(page(items, next))
}

async fn show(Path((project, process)): Path<(String, String)>) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(view(find_process(p.id, &process).await?, true)))
}

fn name_taken() -> ApiError {
    ApiError::conflict(
        "project_process.name_taken",
        "a project process of this Project already uses this name",
    )
}

async fn create(
    Path(project): Path<String>,
    body: Result<Json<StrictValue>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let Json(StrictValue(body)) = body?;
        let p = find_project(&project).await?;
        let body = parse_body(body, SpecWrite::Create)?;
        let mut spec = body.spec.as_ref().map(|s| merge_spec(None, s));
        let (name, environments) = validate(
            &body.name,
            &body.environments,
            spec.as_ref(),
            None,
            body.spec.as_ref(),
        )?;
        let mut spec = spec.take().expect("validated");
        normalize_volumes(&mut spec);
        if pdb::get_project_process(p.id, &name).await?.is_some() {
            return Err(name_taken());
        }
        let d = ProjectProcess {
            id: Uuid::new_v4().to_string(),
            project_id: p.id,
            name,
            environments,
            spec,
        };
        pdb::save_project_process(&d, Utc::now()).await?;
        Ok((StatusCode::CREATED, data(view(d, true))).into_response())
    })
    .await
}

/// Replaces the name and environments and applies the sent spec members to the stored spec.
async fn update(
    Path((project, process)): Path<(String, String)>,
    body: Result<Json<StrictValue>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let Json(StrictValue(body)) = body?;
        let p = find_project(&project).await?;
        let body = parse_body(body, SpecWrite::Update)?;
        let stored = find_process(p.id, &process).await?;
        let spec = body
            .spec
            .as_ref()
            .map(|s| merge_spec(Some(&stored.spec), s));
        let (name, environments) = validate(
            &body.name,
            &body.environments,
            spec.as_ref(),
            Some(&stored.spec),
            body.spec.as_ref(),
        )?;
        let mut spec = spec.expect("validated");
        // A redacted value keeps the stored value of the same key.
        if let Some(Value::Object(env)) = spec.get_mut("environment") {
            let old = stored.spec.get("environment").and_then(Value::as_object);
            for (k, v) in env.iter_mut() {
                if v.as_str() != Some(REDACTED) {
                    continue;
                }
                match old.and_then(|o| o.get(k)).filter(|o| o.is_string()) {
                    Some(o) => *v = o.clone(),
                    None => {
                        return Err(ApiError::validation(
                            "spec.environment",
                            "a redacted value must name an existing environment key",
                        ));
                    }
                }
            }
        }
        normalize_volumes(&mut spec);
        if name != stored.name && pdb::get_project_process(p.id, &name).await?.is_some() {
            return Err(name_taken());
        }
        let d = ProjectProcess {
            id: stored.id,
            project_id: p.id,
            name,
            environments,
            spec,
        };
        pdb::save_project_process(&d, Utc::now()).await?;
        Ok(data(view(d, true)))
    })
    .await
}

async fn destroy(Path((project, process)): Path<(String, String)>) -> ApiResult {
    let p = find_project(&project).await?;
    let d = find_process(p.id, &process).await?;
    pdb::delete_project_process(&d.id).await?;
    Ok(data(view(d, true)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn check(envs: &[&str], spec: Value) -> Vec<String> {
        let mut e = Errors::default();
        let envs: Vec<String> = envs.iter().map(|s| (*s).to_owned()).collect();
        validate_spec(&mut e, &obj(spec), &envs, None, None);
        match e.finish() {
            Ok(()) => vec![],
            Err(err) => vec![format!("{err:?}")],
        }
    }

    #[test]
    fn accepts_valid_specs() {
        assert!(
            check(
                &["production"],
                json!({
                    "runtime": "systemd",
                    "command": ["/usr/bin/php", "artisan", "queue:work"],
                    "restart_on_deploy": false,
                    "health_check": {"command": ["/usr/bin/curl", "-fsS", "http://127.0.0.1:8080/up"], "timeout_seconds": 15}
                })
            )
            .is_empty()
        );
        assert!(
            check(
                &["production", "development"],
                json!({
                    "runtime": "docker", "command": ["redis-server"], "image": "redis:7",
                    "ports": ["127.0.0.1:6379:6379/tcp"], "environment": {"A_B": "x"},
                    "volumes": [{"source": "data", "target": "/data", "read_only": true}],
                    "restart_policy": "always", "keep_alive": null,
                })
            )
            .is_empty()
        );
        assert!(check(&["development"], json!({"runtime": "systemd", "command": ["php", "artisan", "horizon"], "environment": {"X": "1"}, "restart_on_deploy": true, "required_mount_paths": ["/srv/a"]})).is_empty());
        assert!(check(&["development"], json!({"runtime": "systemd", "command": presets::definition_command(VITE).unwrap(), "preset": "vite", "preset_version": 1})).is_empty());
    }

    #[test]
    fn refuses_invalid_specs() {
        let bad = [
            (
                &["production"][..],
                json!({"runtime": "systemd", "command": ["php"]}),
            ),
            (
                &["production"],
                json!({"runtime": "docker", "command": ["x"]}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "image": "redis"}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": []}),
            ),
            (
                &["production"],
                json!({"runtime": "lxc", "command": ["/x"]}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "ports": ["80:80"]}),
            ),
            (
                &["production"],
                json!({"runtime": "docker", "image": "r", "command": ["x"], "ports": ["0:80"]}),
            ),
            (
                &["production"],
                json!({"runtime": "docker", "image": "r", "command": ["x"], "environment": {"1A": "x"}}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "environment": {"A": "x"}}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "restart_on_deploy": "yes"}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "health_check": {"command": []}}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "health_check": {"command": ["bin/check"]}}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "health_check": {"command": ["/bin/true"], "timeout_seconds": 121}}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x"], "working_directory": "/a/../b"}),
            ),
            (
                &["production"],
                json!({"runtime": "systemd", "command": ["/x\n"]}),
            ),
            (
                &["development"],
                json!({"runtime": "systemd", "command": ["/x"], "required_mount_paths": ["/a/"]}),
            ),
            (
                &["development"],
                json!({"runtime": "systemd", "command": ["vite"], "preset": "vite"}),
            ),
            (
                &["development"],
                json!({"runtime": "systemd", "command": presets::definition_command(VITE).unwrap(), "preset": "vp-dev"}),
            ),
            (
                &["development"],
                json!({"runtime": "systemd", "command": ["/x"], "preset_version": 1}),
            ),
        ];
        for (envs, spec) in bad {
            assert!(!check(envs, spec.clone()).is_empty(), "{spec}");
        }
    }

    /// systemd reads a unit's environment file as root, so a Project process names one only inside the Instance's
    /// workspace: never a node's Gateway or agent secrets or another Process's root-only file.
    #[test]
    fn the_environment_file_stays_in_the_workspace() {
        let spec =
            |file: &str| json!({"runtime": "systemd", "command": ["/x"], "environment_file": file});
        assert!(check(&["development"], spec("/srv/workspace/apps/web/.env")).is_empty());
        for bad in [
            "/etc/orbit/gateway.env",
            "/etc/orbit/agent.env",
            "/etc/orbit/processes/7/abc.env",
            "/srv/workspace",
            "/srv/workspace/../etc/shadow",
            "/srv/workspace2/.env",
        ] {
            let errors = check(&["development"], spec(bad));
            assert!(
                errors.iter().any(|e| e.contains("spec.environment_file")),
                "{bad}: {errors:?}"
            );
        }
    }

    /// nckrtl's captured vp-dev Process, as Orbit captures one.
    fn vp_dev_spec() -> Map<String, Value> {
        obj(json!({
            "runtime": "systemd",
            "command": ["vp", "dev", "--host=0.0.0.0", "--port=${ORBIT_DEV_SERVER_PORT}", "--strictPort", "--base=/__orbit/vite/"],
            "working_directory": "/srv/workspace",
            "restart_policy": "on-failure",
            "keep_alive": false,
            "restart_on_deploy": false,
            "environment_file": "/srv/workspace/.env",
            "preset": "vp-dev",
            "preset_version": 1,
        }))
    }

    fn check_edit(stored: &Map<String, Value>, sent: Value) -> Vec<String> {
        let sent = obj(sent);
        let merged = merge_spec(Some(stored), &sent);
        let mut e = Errors::default();
        validate_spec(
            &mut e,
            &merged,
            &["development".to_owned()],
            Some(stored),
            Some(&sent),
        );
        match e.finish() {
            Ok(()) => vec![],
            Err(err) => vec![format!("{err:?}")],
        }
    }

    #[test]
    fn a_captured_vp_dev_process_can_be_edited() {
        let stored = vp_dev_spec();
        assert_eq!(
            check_edit(&stored, json!({"restart_on_deploy": true})),
            Vec::<String>::new()
        );
        assert_eq!(
            check_edit(&stored, json!({"environment": {"A": "1"}})),
            Vec::<String>::new()
        );
        // The preset owns its command, its name and its version.
        assert!(!check_edit(&stored, json!({"command": ["vp", "dev"]})).is_empty());
        assert!(!check_edit(&stored, json!({"preset": "vite"})).is_empty());
        assert!(!check_edit(&stored, json!({"preset_version": null})).is_empty());
    }

    #[test]
    fn a_new_vp_dev_process_takes_its_canonical_command() {
        // nckrtl's vp-dev comes over as a new Project process: Omega has no capture step.
        assert_eq!(
            check(&["development"], Value::Object(vp_dev_spec())),
            Vec::<String>::new()
        );
        let mut other = vp_dev_spec();
        other.insert("command".into(), json!(["vp", "dev"]));
        assert!(!check(&["development"], Value::Object(other)).is_empty());
        let mut production = vp_dev_spec();
        production.remove("environment_file");
        assert!(!check(&["development", "production"], Value::Object(production)).is_empty());
        let mut unknown = vp_dev_spec();
        unknown.insert("preset".into(), json!("next-dev"));
        assert!(!check(&["development"], Value::Object(unknown)).is_empty());
    }

    #[test]
    fn merge_keeps_unsent_members_and_resets_on_runtime_change() {
        let stored = obj(
            json!({"runtime": "docker", "image": "r", "command": ["x"], "restart_policy": "always"}),
        );
        let merged = merge_spec(
            Some(&stored),
            &obj(json!({"command": ["y"], "restart_policy": null})),
        );
        assert_eq!(
            Value::Object(merged),
            json!({"runtime": "docker", "image": "r", "command": ["y"]})
        );
        let merged = merge_spec(
            Some(&stored),
            &obj(json!({"runtime": "systemd", "command": ["/y"]})),
        );
        assert_eq!(
            Value::Object(merged),
            json!({"runtime": "systemd", "command": ["/y"]})
        );
    }

    #[test]
    fn redacted_values_only_as_whole_environment_values() {
        let spec = json!({
            "command": ["/x", REDACTED],
            "environment": {"A": REDACTED, "B": "x[REDACTED]"}
        });
        assert_eq!(
            redacted_spec_fields(&spec, SpecWrite::Update),
            ["spec.command.1", "spec.environment.B"]
        );
    }

    #[test]
    fn names_and_ports() {
        assert!(valid_name("queue-worker"));
        assert!(!valid_name("-a"));
        assert!(!valid_name("Web"));
        assert!(valid_port("8080:80"));
        assert!(valid_port("10.0.0.1:8080:80/udp"));
        assert!(!valid_port("80"));
        assert!(!valid_port("8080:80/sctp"));
        assert!(!valid_port("70000:80"));
    }
}
