//! The Hub's OpenAPI 3.1 document: the operations defined in `orbit-hub-shared-operations` and
//! `orbit-hub-operations` and the component schemas their wire types derive, written into
//! `docs/openapi.json`.
//!
//! The document is the only copy. [`assemble`] reads it, writes the owned slots and leaves every
//! other byte as it was:
//!
//! - each [`Operation`] owns its `paths/<path>/<method>`;
//! - each schema [`components()`] derives owns its `components/schemas/<name>`.
//! - TaskListItem and TaskSummary project Task fields with the board statuses and derived counts.
//! - [`orbit_hub_operations::task::HubTaskState`] owns `components/schemas/Task/properties/hub`
//!   within the otherwise hand-written task schema.
//!   [`orbit_hub_operations::task::ObjectiveResult`] owns the items of
//!   `components/schemas/TaskCheck/properties/objective_results`.
//!   [`orbit_hub_operations::task::TaskObjective`] owns the items of the optional
//!   `components/schemas/Task/properties/objectives` list and
//!   [`orbit_hub_operations::task::TaskDeliveryRevision`] owns the items of
//!   `components/schemas/Task/properties/delivery_revisions` (optional, never in `required`).
//!
//! An owned slot has one author, the Rust definition: whatever the document held there is the
//! previous output, and a hand edit there is drift that `--check` reports and a write replaces.
//! Everything else (other paths, `info`, `servers`, shared parameters and answers) is still
//! written by hand and is referenced, never copied.
//!
//! The output is written the way `docs/openapi.json` is written (two-space indent, ASCII with
//! `\uXXXX` escapes, a trailing newline), so an unchanged slot keeps its bytes.

use std::{
    collections::{BTreeMap, HashSet},
    fmt, io,
    path::Path,
};

use orbit_hub_shared_operations::{Access, Body, Operation, Parameter, Response, Scalar, Schema};
use serde::Serialize;
use serde_json::{Map, Value, json};

mod components;

pub use components::components;

/// Every defined operation, in the order the document places them: `orbit-hub-shared-operations`'
/// (the ones Conn shares), then `orbit-hub-operations`'.
pub fn operations() -> Vec<&'static Operation> {
    orbit_hub_shared_operations::OPERATIONS
        .iter()
        .chain(orbit_hub_operations::OPERATIONS)
        .copied()
        .collect()
}

/// The operation extension that says whether the operation is HTTP only, never an MCP tool,
/// because its answer carries a secret (`Auth::http_only`). Every derived operation carries it and
/// only the exporter writes it, so it also marks the operations this crate owns: one that carries
/// it without a definition is a leftover ([`ExportError::Orphan`]).
pub const HTTP_ONLY: &str = "x-orbit-http-only";

/// HTTP methods an OpenAPI path item may hold.
const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// The fixture files under `contracts/` that examples name, by file name.
#[derive(Debug, Default)]
pub struct Fixtures(BTreeMap<String, Value>);

impl Fixtures {
    /// Reads every fixture file the operations name from `dir`.
    pub fn load(dir: &Path, operations: &[&Operation]) -> Result<Self, ExportError> {
        let mut files = BTreeMap::new();
        for example in operations.iter().flat_map(|op| examples(op)) {
            if files.contains_key(example.file) {
                continue;
            }
            let path = dir.join(example.file);
            let bytes = std::fs::read(&path)
                .map_err(|e| ExportError::Input(format!("{}: {e}", path.display())))?;
            let value = serde_json::from_slice(&bytes)
                .map_err(|e| ExportError::Input(format!("{}: {e}", path.display())))?;
            files.insert(example.file.to_owned(), value);
        }
        Ok(Self(files))
    }

    /// Fixtures from values already read, by file name.
    pub fn from_values(files: impl IntoIterator<Item = (String, Value)>) -> Self {
        Self(files.into_iter().collect())
    }
}

fn examples(op: &Operation) -> impl Iterator<Item = &'static orbit_hub_shared_operations::Example> {
    let responses: &'static [Response] = op.responses;
    responses.iter().flat_map(|r| match r.body {
        Body::Json { examples, .. } => examples,
        Body::Component(_) => &[],
    })
}

/// Why a document cannot be assembled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportError {
    /// A file could not be read or is not JSON, or the base has no `paths`.
    Input(String),
    /// Two definitions own the same slot or `operationId`.
    DuplicateDefinition(String),
    /// The document has no path item for an owned operation.
    NoSlot {
        /// The `operationId`.
        operation_id: &'static str,
        /// The owned path.
        path: &'static str,
    },
    /// The document holds an owned `operationId` in another slot.
    SecondOwner {
        /// The `operationId`.
        operation_id: &'static str,
        /// Where the document holds it, as a JSON pointer.
        at: String,
    },
    /// A path item holds no operation after assembly: nobody owns it.
    Unowned(String),
    /// An operation carries [`HTTP_ONLY`] but no definition owns it: a derived operation whose
    /// definition was removed. Remove it from the document too.
    Orphan(String),
    /// A component is missing from the document, is not derived although an owned operation names
    /// it, or a `$ref` does not resolve.
    Component(String),
    /// A response's description does not name one of its codes, or its example is not that status.
    Response(String),
}

impl fmt::Display for ExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Input(e) => write!(f, "input: {e}"),
            Self::DuplicateDefinition(e) => write!(f, "defined twice: {e}"),
            Self::NoSlot { operation_id, path } => {
                write!(f, "{operation_id}: the document has no path {path}")
            }
            Self::SecondOwner { operation_id, at } => {
                write!(f, "{operation_id}: the document also holds it at {at}")
            }
            Self::Unowned(path) => write!(f, "{path}: no operation owns this path"),
            Self::Orphan(at) => write!(f, "{at}: carries {HTTP_ONLY} but no definition owns it"),
            Self::Component(e) => write!(f, "component: {e}"),
            Self::Response(e) => write!(f, "response: {e}"),
        }
    }
}

impl std::error::Error for ExportError {}

/// An assembled document.
#[derive(Debug)]
pub struct Assembly {
    /// The document.
    pub document: Value,
    /// The JSON pointers where the assembled document differs from the base: `+` added, `-`
    /// removed, `~` changed. Empty when the base is current.
    pub drift: Vec<String>,
}

impl Assembly {
    /// The document's bytes, written as `docs/openapi.json` is.
    pub fn to_bytes(&self) -> Vec<u8> {
        to_bytes(&self.document)
    }
}

/// Writes `operations` and the derived component schemas into `base`.
pub fn assemble(
    base: &[u8],
    operations: &[&Operation],
    fixtures: &Fixtures,
) -> Result<Assembly, ExportError> {
    let before: Value =
        serde_json::from_slice(base).map_err(|e| ExportError::Input(format!("base: {e}")))?;
    let mut document = before.clone();
    let mut slots = HashSet::new();
    let mut ids = HashSet::new();
    for op in operations {
        if !slots.insert((op.path, op.method)) {
            return Err(ExportError::DuplicateDefinition(format!(
                "{} {}",
                op.method.as_str(),
                op.path
            )));
        }
        if !ids.insert(op.operation_id) {
            return Err(ExportError::DuplicateDefinition(op.operation_id.to_owned()));
        }
    }

    let derived = components();
    let schemas = document
        .pointer_mut("/components/schemas")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| ExportError::Input("base: no components/schemas object".into()))?;
    for (name, schema) in &derived {
        let slot = schemas.get_mut(name).ok_or_else(|| {
            ExportError::Component(format!(
                "components/schemas/{name} is derived but the document has no slot for it"
            ))
        })?;
        *slot = schema.clone();
    }

    if let Some(input) = schemas.get_mut("TaskObjectiveInput") {
        *input = components::objective_input();
    }

    // The schema discovery probe replaces whole components with placeholders.
    if let Some(properties) = schemas
        .get_mut("Task")
        .and_then(|task| task.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        // The owned slots end the properties in this order, so one restored after a hand removal lands where it was.
        properties.shift_remove("objectives");
        properties.shift_remove("hub");
        properties.shift_remove("delivery_revisions");
        properties.insert(
            "objectives".into(),
            components::task_list::<orbit_hub_operations::task::TaskObjective>(),
        );
        properties.insert(
            "hub".into(),
            components::task_schema::<orbit_hub_operations::task::HubTaskState>(),
        );
        properties.insert(
            "delivery_revisions".into(),
            components::delivery_revisions(),
        );
    }

    if let Some(counts) = schemas.get_mut("TaskLaneCounts") {
        *counts = components::task_schema::<orbit_hub_operations::task::TaskLaneCounts>();
    }
    // Project the list fields explicitly. Detail fields added to Task stay out of the summary.
    if let Some(fields) = schemas
        .get("Task")
        .and_then(|task| task["properties"].as_object())
        && schemas.contains_key("TaskSummary")
    {
        let mut properties = Map::new();
        for name in [
            "id",
            "number",
            "parent_id",
            "project",
            "instance_id",
            "start_waiting",
            "wake_waiting",
            "start_requested_at",
            "title",
            "link",
            "status",
            "mode",
            "owner",
            "manual_gate",
            "manual_gate_context",
            "issue",
            "pull_request",
            "last_admission_refusal",
            "merge_commit_sha",
            "merged_at",
            "tokens",
            "line_diff",
            "objective_counts",
            "deployed_at",
            "deploy_commit",
            "deploy_release_id",
            "deploy_outcome",
            "needs_attention",
            "attention",
            "problem",
            "todo_readiness",
            "ready_at",
            "todo_since",
            "started_at",
            "ended_at",
            "created_at",
            "updated_at",
            "last_activity_at",
            "archived_at",
            "hub",
        ] {
            let field = fields
                .get(name)
                .ok_or_else(|| ExportError::Component(format!("missing Task property {name}")))?;
            properties.insert(name.into(), field.clone());
        }
        // The board groups these stored statuses too. The status filter still accepts
        // only the current lifecycle's statuses.
        if let Some(statuses) = properties["status"]["enum"].as_array_mut() {
            statuses.extend([json!("reserved"), json!("settling")]);
        }
        // The full list accepts the same board statuses. Reference the detail properties
        // individually so task:show and mutation responses retain their stricter status enum.
        if schemas.contains_key("TaskListItem") {
            let mut full = Map::new();
            for name in fields.keys() {
                // `tokens` states its integer type in place: the credential guards read a field's own type
                // to tell a count from a secret.
                let schema = if matches!(name.as_str(), "status" | "tokens") {
                    properties[name].clone()
                } else {
                    json!({"$ref": format!("#/components/schemas/Task/properties/{name}")})
                };
                full.insert(name.clone(), schema);
            }
            schemas.insert(
                "TaskListItem".into(),
                json!({
                    "type": "object",
                    "required": schemas["Task"]["required"],
                    "properties": full,
                }),
            );
        }
        properties.insert(
            "subtask_counts".into(),
            components::task_schema::<orbit_hub_operations::task::SubtaskCounts>(),
        );
        schemas.insert(
            "TaskSummary".into(),
            json!({
                "type": "object",
                "required": properties.keys().collect::<Vec<_>>(),
                "properties": properties,
            }),
        );
    }

    if let Some(properties) = schemas
        .get_mut("TaskCheck")
        .and_then(|check| check.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            "objective_results".into(),
            components::task_list::<orbit_hub_operations::task::ObjectiveResult>(),
        );
    }

    let fragments = operations
        .iter()
        .map(|op| fragment(op, &document, &derived, fixtures))
        .collect::<Result<Vec<_>, _>>()?;
    let paths = document
        .get_mut("paths")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| ExportError::Input("base: no paths object".into()))?;
    for op in operations {
        for (path, item) in paths.iter() {
            for method in METHODS {
                let held = item.get(method).and_then(|o| o.get("operationId"));
                let slot = path == op.path && method == op.method.openapi_key();
                if held.and_then(Value::as_str) == Some(op.operation_id) && !slot {
                    return Err(ExportError::SecondOwner {
                        operation_id: op.operation_id,
                        at: pointer(&["paths", path, method]),
                    });
                }
            }
        }
    }
    for (op, fragment) in operations.iter().zip(fragments) {
        let item = paths
            .get_mut(op.path)
            .and_then(Value::as_object_mut)
            .ok_or(ExportError::NoSlot {
                operation_id: op.operation_id,
                path: op.path,
            })?;
        item.insert(op.method.openapi_key().to_owned(), fragment);
    }
    for (path, item) in paths.iter() {
        for method in METHODS {
            let derived = item.get(method).is_some_and(|o| o.get(HTTP_ONLY).is_some());
            if derived
                && !slots
                    .iter()
                    .any(|(p, m)| *p == path && m.openapi_key() == method)
            {
                return Err(ExportError::Orphan(pointer(&["paths", path, method])));
            }
        }
        let owned = item
            .as_object()
            .is_some_and(|o| METHODS.iter().any(|m| o.contains_key(*m)) || o.contains_key("$ref"));
        if !owned {
            return Err(ExportError::Unowned(path.clone()));
        }
    }
    unresolved_refs(&document)?;

    let mut drift = Vec::new();
    diff("", &before, &document, &mut drift);
    Ok(Assembly { document, drift })
}

/// Fails on the first `$ref` in `document` that names no value in it.
fn unresolved_refs(document: &Value) -> Result<(), ExportError> {
    fn walk<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::Object(o) => {
                for (k, v) in o {
                    match (k.as_str(), v) {
                        ("$ref", Value::String(r)) => out.push(r),
                        // Example values are data, not schema.
                        ("example" | "examples", _) => {}
                        _ => walk(v, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut refs = Vec::new();
    walk(document, &mut refs);
    match refs.into_iter().find(|r| {
        r.strip_prefix('#')
            .is_none_or(|at| document.pointer(at).is_none())
    }) {
        Some(r) => Err(ExportError::Component(format!("$ref {r} does not resolve"))),
        None => Ok(()),
    }
}

/// The OpenAPI operation object `op` derives, checked against `base`'s components and the
/// `derived` schemas.
pub fn fragment(
    op: &Operation,
    base: &Value,
    derived: &Map<String, Value>,
    fixtures: &Fixtures,
) -> Result<Value, ExportError> {
    let mut out = Map::new();
    out.insert("operationId".into(), op.operation_id.into());
    out.insert("summary".into(), op.summary.into());
    if op.auth.access == Access::Public {
        out.insert("security".into(), json!([]));
    }
    out.insert("tags".into(), json!(op.tags));
    out.insert("description".into(), op.description.into());
    if !op.parameters.is_empty() {
        let params = op
            .parameters
            .iter()
            .map(|p| parameter(p, base))
            .collect::<Result<Vec<_>, _>>()?;
        out.insert("parameters".into(), Value::Array(params));
    }
    let mut responses = Map::new();
    for r in op.responses {
        responses.insert(
            r.status.to_string(),
            response(op, r, base, derived, fixtures)?,
        );
    }
    out.insert("responses".into(), Value::Object(responses));
    out.insert(HTTP_ONLY.into(), op.auth.http_only.into());
    Ok(Value::Object(out))
}

fn component<'a>(base: &'a Value, kind: &str, name: &str) -> Result<&'a Value, ExportError> {
    base.get("components")
        .and_then(|c| c.get(kind))
        .and_then(|c| c.get(name))
        .ok_or_else(|| ExportError::Component(format!("components/{kind}/{name} is missing")))
}

fn reference(kind: &str, name: &str) -> Value {
    json!({ "$ref": format!("#/components/{kind}/{name}") })
}

fn parameter(p: &Parameter, base: &Value) -> Result<Value, ExportError> {
    match *p {
        Parameter::Component {
            name,
            location,
            component: key,
        } => {
            let c = component(base, "parameters", key)?;
            if c.get("name").and_then(Value::as_str) != Some(name)
                || c.get("in").and_then(Value::as_str) != Some(location.as_str())
            {
                return Err(ExportError::Component(format!(
                    "components/parameters/{key} is not {} parameter {name}",
                    location.as_str()
                )));
            }
            Ok(reference("parameters", key))
        }
        Parameter::Path {
            name,
            description,
            schema,
            example,
        } => Ok(json!({
            "name": name,
            "in": "path",
            "required": true,
            "description": description,
            "schema": scalar(schema),
            "example": example,
        })),
        Parameter::Query {
            name,
            description,
            schema,
            example,
        } => Ok(json!({
            "name": name,
            "in": "query",
            "required": true,
            "description": description,
            "schema": scalar(schema),
            "example": example,
        })),
    }
}

fn scalar(s: Scalar) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), s.ty.into());
    if let Some(format) = s.format {
        out.insert("format".into(), format.into());
    }
    Value::Object(out)
}

/// A body schema. It names only derived schemas, so its shape has the wire type as its author.
fn schema(s: Schema, derived: &Map<String, Value>) -> Result<Value, ExportError> {
    let name = match s {
        Schema::Component(name) | Schema::Data(name) => name,
    };
    if !derived.contains_key(name) {
        return Err(ExportError::Component(format!(
            "components/schemas/{name} is not derived from a wire type"
        )));
    }
    Ok(match s {
        Schema::Component(_) => reference("schemas", name),
        Schema::Data(_) => json!({
            "type": "object",
            "required": ["data"],
            "properties": { "data": reference("schemas", name) },
        }),
    })
}

fn names_codes(op: &Operation, r: &Response, description: &str) -> Result<(), ExportError> {
    match r
        .codes
        .iter()
        .find(|c| !description.contains(&format!("`{}`", c.code)))
    {
        Some(c) => Err(ExportError::Response(format!(
            "{} {}: the description does not name `{}`",
            op.operation_id, r.status, c.code
        ))),
        None => Ok(()),
    }
}

fn response(
    op: &Operation,
    r: &Response,
    base: &Value,
    derived: &Map<String, Value>,
    fixtures: &Fixtures,
) -> Result<Value, ExportError> {
    let (description, body_schema, examples) = match r.body {
        Body::Component(name) => {
            let c = component(base, "responses", name)?;
            let description = c.get("description").and_then(Value::as_str).unwrap_or("");
            names_codes(op, r, description)?;
            if !r.headers.is_empty() {
                return Err(ExportError::Response(format!(
                    "{} {}: a shared response cannot carry this operation's headers",
                    op.operation_id, r.status
                )));
            }
            return Ok(reference("responses", name));
        }
        Body::Json {
            description,
            schema: s,
            examples,
        } => (description, s, examples),
    };
    names_codes(op, r, description)?;
    let mut out = Map::new();
    out.insert("description".into(), description.into());
    if !r.headers.is_empty() {
        let headers: Map<String, Value> = r
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_owned(),
                    json!({
                        "description": h.description,
                        "schema": { "type": "string", "const": h.value },
                    }),
                )
            })
            .collect();
        out.insert("headers".into(), Value::Object(headers));
    }
    let mut media = Map::new();
    media.insert("schema".into(), schema(body_schema, derived)?);
    if !examples.is_empty() {
        let mut named = Map::new();
        for e in examples {
            let entry = fixtures
                .0
                .get(e.file)
                .and_then(|f| f.get(e.key))
                .ok_or_else(|| {
                    ExportError::Response(format!(
                        "{}: no fixture {}#{}",
                        op.operation_id, e.file, e.key
                    ))
                })?;
            if entry.get("status").and_then(Value::as_u64) != Some(u64::from(r.status)) {
                return Err(ExportError::Response(format!(
                    "{} {}: fixture {}#{} has another status",
                    op.operation_id, r.status, e.file, e.key
                )));
            }
            let value = entry.get("answer").cloned().unwrap_or(Value::Null);
            named.insert(
                e.name.into(),
                json!({ "summary": e.summary, "value": value }),
            );
        }
        media.insert("examples".into(), Value::Object(named));
    }
    out.insert(
        "content".into(),
        json!({ "application/json": Value::Object(media) }),
    );
    Ok(Value::Object(out))
}

/// A JSON pointer of `parts`.
fn pointer(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|p| format!("/{}", p.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// The JSON pointers where `b` differs from `a`: `+` only in `b`, `-` only in `a`, `~` changed
/// (for an object, `~` with ` (order)` when only its key order changed).
pub fn diff(at: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (k, v) in x {
                let here = format!("{at}{}", pointer(&[k]));
                match y.get(k) {
                    Some(w) => diff(&here, v, w, out),
                    None => out.push(format!("-{here}")),
                }
            }
            for k in y.keys().filter(|k| !x.contains_key(*k)) {
                out.push(format!("+{at}{}", pointer(&[k])));
            }
            let common = |m: &Map<String, Value>, n: &Map<String, Value>| {
                m.keys()
                    .filter(|k| n.contains_key(*k))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if common(x, y) != common(y, x) {
                out.push(format!("~{at} (order)"));
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (v, w)) in x.iter().zip(y).enumerate() {
                diff(&format!("{at}/{i}"), v, w, out);
            }
        }
        _ if a == b => {}
        _ => out.push(format!("~{at}")),
    }
}

/// `value` as `docs/openapi.json` is written: two-space indent, `": "`, ASCII only (`\uXXXX`
/// escapes, as Python's `json.dumps(indent=2, ensure_ascii=True)`), and a trailing newline.
pub fn to_bytes(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, AsciiPretty::default());
    // Writing a `Value` to a `Vec` cannot fail.
    let _ = value.serialize(&mut ser);
    out.push(b'\n');
    out
}

/// serde_json's pretty formatter, with every non-ASCII character escaped.
#[derive(Debug, Default)]
struct AsciiPretty(serde_json::ser::PrettyFormatter<'static>);

impl serde_json::ser::Formatter for AsciiPretty {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        s: &str,
    ) -> io::Result<()> {
        let mut rest = s;
        while let Some(i) = rest.find(|c: char| !(' '..='~').contains(&c)) {
            w.write_all(&rest.as_bytes()[..i])?;
            let c = rest[i..].chars().next().unwrap_or_default();
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                write!(w, "\\u{unit:04x}")?;
            }
            rest = &rest[i + c.len_utf8()..];
        }
        w.write_all(rest.as_bytes())
    }

    fn begin_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
}
