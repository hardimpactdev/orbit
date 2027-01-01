//! The published Hub document serves `conn-environment-session`, `operation-show`,
//! `instance-wake` and `conn-me` exactly as their Rust definitions in `contracts/hub-shared-operations`
//! say: path, method, parameters, statuses, codes, bodies, examples, and the shapes of the schemas
//! their wire types read.
//!
//! Nothing is generated for these operations (`contract` in `operations.txt`), so these
//! tests, not the generator, catch a document that drifts from the definitions Conn decodes
//! with. Each failure names the operation or schema with `CONTRACT`.
//!
//! The wire types are checked by behaviour, not by reading their code: a field is required when
//! the Rust type refuses a sample without it, nullable when it takes `null`, and typed when it
//! refuses a value of another JSON type.

use std::collections::BTreeSet;

use conn_hub_api::ops::CONTRACT_OPERATION_IDS;
use orbit_hub_shared_operations::{
    Access, Body, ConnMe, ErrorBody, HeldSession, Location, Operation, OperationRecord,
    OperationStatus, Parameter, ProgressPhase, Schema, TaskTarget, TaskTargetKind, TokenType,
    conn_environment_session as session, conn_me, instance_wake as wake, operation_show as show,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// Orbit's `docs/openapi.json` in this monorepo, the document the Hub serves.
fn document() -> Value {
    let text = std::fs::read_to_string(format!("{ROOT}/../../../../../docs/openapi.json"))
        .expect("docs/openapi.json");
    serde_json::from_str(&text).expect("the document is JSON")
}

/// The shared fixture under `contracts/` that a definition's examples name.
fn fixture(file: &str) -> Value {
    let text = std::fs::read_to_string(format!("{ROOT}/../../../../../contracts/{file}"))
        .unwrap_or_else(|error| panic!("contracts/{file}: {error}"));
    serde_json::from_str(&text).expect("the fixture is JSON")
}

/// `#/components/<kind>/<name>`'s value.
fn component<'a>(doc: &'a Value, kind: &str, name: &str) -> &'a Value {
    doc.pointer(&format!("/components/{kind}/{name}"))
        .unwrap_or_else(|| panic!("CONTRACT: the document has no components/{kind}/{name}"))
}

/// The schema behind a `$ref`, or the schema itself.
fn resolve<'a>(doc: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(target) => {
            let name = target
                .strip_prefix("#/components/schemas/")
                .unwrap_or_else(|| panic!("CONTRACT: unexpected $ref {target}"));
            resolve(doc, component(doc, "schemas", name))
        }
        None => schema,
    }
}

fn reference(kind: &str, name: &str) -> Value {
    json!({ "$ref": format!("#/components/{kind}/{name}") })
}

/// The body schema a definition's [`Schema`] publishes.
fn published_schema(schema: Schema) -> Value {
    match schema {
        Schema::Component(name) => reference("schemas", name),
        Schema::Data(name) => json!({
            "type": "object",
            "required": ["data"],
            "properties": { "data": reference("schemas", name) }
        }),
    }
}

fn statuses_of(item: &Value) -> Vec<u16> {
    let mut statuses: Vec<u16> = item["responses"]
        .as_object()
        .map(|responses| {
            responses
                .keys()
                .map(|status| status.parse().expect("a numeric status"))
                .collect()
        })
        .unwrap_or_default();
    statuses.sort_unstable();
    statuses
}

/// Every part of `op` the document publishes, compared with the definition.
fn check_operation(doc: &Value, op: &Operation) {
    let id = op.operation_id;
    let item = doc
        .pointer(&format!(
            "/paths/{}/{}",
            op.path.replace('~', "~0").replace('/', "~1"),
            op.method.openapi_key()
        ))
        .unwrap_or_else(|| {
            panic!(
                "CONTRACT {id}: the document serves no {} {}",
                op.method.as_str(),
                op.path
            )
        });
    assert_eq!(item["operationId"], id, "CONTRACT {id}: operationId");

    // Who may call it: a WireGuard peer, never a bearer the transport would have to send.
    let security = item.get("security").or_else(|| doc.get("security"));
    let schemes: Vec<&str> = security
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|requirement| requirement.keys().map(String::as_str))
        .collect();
    match op.auth.access {
        Access::Public => assert_eq!(
            security,
            Some(&json!([])),
            "CONTRACT {id}: a public route publishes `security: []`"
        ),
        Access::WireGuardPeer | Access::ServingNodeGrant | Access::AnyNodeGrant => assert!(
            schemes.iter().all(|scheme| *scheme == "wireguardPeer"),
            "CONTRACT {id}: published security {schemes:?}, the definition admits a WireGuard peer only"
        ),
    }

    // Parameters, in order.
    let parameters = item["parameters"].as_array().cloned().unwrap_or_default();
    assert_eq!(
        parameters.len(),
        op.parameters.len(),
        "CONTRACT {id}: parameters"
    );
    for (published, parameter) in parameters.iter().zip(op.parameters) {
        match parameter {
            Parameter::Component {
                name,
                location,
                component: key,
            } => {
                assert_eq!(
                    *published,
                    reference("parameters", key),
                    "CONTRACT {id}: parameter {name}"
                );
                let shared = component(doc, "parameters", key);
                assert_eq!(shared["name"], *name, "CONTRACT {id}: parameter name");
                assert_eq!(
                    shared["in"],
                    location.as_str(),
                    "CONTRACT {id}: {name} location"
                );
                if *location == Location::Path {
                    assert_eq!(shared["required"], true, "CONTRACT {id}: {name} required");
                }
            }
            Parameter::Path {
                name,
                schema,
                description: _,
                example: _,
            }
            | Parameter::Query {
                name,
                schema,
                description: _,
                example: _,
            } => {
                assert_eq!(published["name"], *name, "CONTRACT {id}: parameter name");
                assert_eq!(
                    published["in"],
                    parameter.location().as_str(),
                    "CONTRACT {id}: {name} location"
                );
                assert_eq!(
                    published["required"], true,
                    "CONTRACT {id}: {name} required"
                );
                assert_eq!(
                    published["schema"]["type"], schema.ty,
                    "CONTRACT {id}: {name} type"
                );
                assert_eq!(
                    published["schema"].get("format").and_then(Value::as_str),
                    schema.format,
                    "CONTRACT {id}: {name} format"
                );
            }
        }
    }

    // The path's placeholders are the path parameters, in order.
    let placeholders: Vec<&str> = op
        .path
        .split('{')
        .skip(1)
        .filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
        .collect();
    let in_path: Vec<&str> = op
        .parameters
        .iter()
        .filter(|parameter| parameter.location() == Location::Path)
        .map(Parameter::name)
        .collect();
    assert_eq!(placeholders, in_path, "CONTRACT {id}: path parameters");

    // Statuses: every answer the definition decodes, and no other.
    let rust: Vec<u16> = op.responses.iter().map(|r| r.status).collect();
    let published = statuses_of(item);
    assert_eq!(
        published, rust,
        "CONTRACT {id}: published statuses {published:?}, Rust definition {rust:?}"
    );

    for response in op.responses {
        let status = response.status;
        let answer = &item["responses"][status.to_string()];
        let description = match response.body {
            Body::Component(name) => {
                assert_eq!(
                    *answer,
                    reference("responses", name),
                    "CONTRACT {id} {status}: the shared {name} answer"
                );
                component(doc, "responses", name)["description"]
                    .as_str()
                    .unwrap_or_default()
            }
            Body::Json {
                schema, examples, ..
            } => {
                let content = &answer["content"]["application/json"];
                assert_eq!(
                    content["schema"],
                    published_schema(schema),
                    "CONTRACT {id} {status}: body schema"
                );
                for example in examples {
                    let expected = &fixture(example.file)[example.key]["answer"];
                    assert_eq!(
                        content["examples"][example.name]["value"], *expected,
                        "CONTRACT {id} {status}: example {} is contracts/{} {}",
                        example.name, example.file, example.key
                    );
                }
                answer["description"].as_str().unwrap_or_default()
            }
        };
        for code in response.codes {
            assert!(
                description.contains(&format!("`{}`", code.code)),
                "CONTRACT {id} {status}: the published answer does not name `{}`",
                code.code
            );
        }
        for header in response.headers {
            let published = answer["headers"][header.name].is_object()
                || description.contains(&format!("{}: {}", header.name, header.value));
            assert!(
                published,
                "CONTRACT {id} {status}: the published answer does not carry {}: {}",
                header.name, header.value
            );
        }
    }
}

#[test]
fn published_conn_environment_session_matches_its_rust_definition() {
    let doc = document();
    check_operation(&doc, &session::OPERATION);
}

#[test]
fn published_operation_show_matches_its_rust_definition() {
    let doc = document();
    check_operation(&doc, &show::OPERATION);
}

#[test]
fn published_instance_wake_matches_its_rust_definition() {
    let doc = document();
    check_operation(&doc, &wake::OPERATION);
    // The optional replay key travels as a header; the Instance is the one path value.
    let key = component(&doc, "parameters", "IdempotencyKey");
    assert_eq!(
        (&key["in"], &key["required"]),
        (&json!("header"), &json!(false)),
        "CONTRACT instance-wake: Idempotency-Key is an optional header"
    );
}

#[test]
fn published_conn_me_matches_its_rust_definition() {
    let doc = document();
    check_operation(&doc, &conn_me::OPERATION);
}

/// Every operation `operations.txt` reads with its Rust definition is checked above, and no other.
#[test]
fn every_contract_operation_is_checked_against_the_document() {
    let mut checked = [
        session::OPERATION.operation_id,
        show::OPERATION.operation_id,
        wake::OPERATION.operation_id,
        conn_me::OPERATION.operation_id,
    ];
    checked.sort_unstable();
    assert_eq!(
        CONTRACT_OPERATION_IDS, checked,
        "CONTRACT: a `contract` operation without its document check"
    );
}

// ---------------------------------------------------------------- schemas against wire types

fn accepts<T: DeserializeOwned>(value: &Value) -> bool {
    serde_json::from_value::<T>(value.clone()).is_ok()
}

/// Every JSON type, for a property published as any JSON value.
const ANY_JSON: [&str; 6] = ["object", "array", "string", "number", "boolean", "null"];

/// A value of the JSON type `ty`.
fn one_of(ty: &str) -> Value {
    match ty {
        "object" => json!({"k": 1}),
        "array" => json!([{"name": "drain", "seconds": 0.5}]),
        "string" => json!("s"),
        "number" => json!(1.5),
        "boolean" => json!(true),
        _ => Value::Null,
    }
}

/// The JSON types a published property schema lists in `type`, after its `$ref`. A property
/// that publishes nothing but a `description` is any JSON value: every type. Anything else
/// (`oneOf`, a schema without `type` that constrains something) fails, so the nullable and type
/// checks below never pass by default.
fn types_of(doc: &Value, label: &str, schema: &Value) -> Vec<String> {
    let schema = resolve(doc, schema);
    if schema
        .as_object()
        .is_some_and(|keys| keys.keys().all(|key| key == "description"))
    {
        return ANY_JSON.map(str::to_owned).to_vec();
    }
    match &schema["type"] {
        Value::String(ty) => vec![ty.clone()],
        Value::Array(types) => types
            .iter()
            .map(|ty| ty.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .unwrap_or_else(|| panic!("CONTRACT {label}: `type` lists a non-string")),
        _ => panic!("CONTRACT {label}: no `type` to compare with Rust"),
    }
}

/// A value of another JSON type than `ty`.
fn other_than(ty: &str) -> Value {
    match ty {
        "string" => json!(7),
        _ => json!("not-the-published-type"),
    }
}

/// Compares the published object schema `label` with the Rust type behind `takes`, using
/// `sample`, a complete value the Rust type takes.
fn check_object(
    doc: &Value,
    label: &str,
    schema: &Value,
    sample: &Value,
    takes: &dyn Fn(&Value) -> bool,
) {
    let schema = resolve(doc, schema);
    assert!(
        takes(sample),
        "CONTRACT {label}: the Rust type takes the sample"
    );
    let sample = sample.as_object().expect("an object sample");
    let properties = schema["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("CONTRACT {label}: the published schema has properties"));
    let published: BTreeSet<&str> = properties.keys().map(String::as_str).collect();
    let rust: BTreeSet<&str> = sample.keys().map(String::as_str).collect();
    assert_eq!(
        published, rust,
        "CONTRACT {label}: published fields, Rust fields"
    );
    let required: BTreeSet<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let with = |field: &str, value: Option<Value>| {
        let mut changed: Map<String, Value> = sample.clone();
        match value {
            Some(value) => changed.insert(field.to_owned(), value),
            None => changed.remove(field),
        };
        Value::Object(changed)
    };
    for (field, property) in properties {
        let field = field.as_str();
        let published_required = required.contains(field);
        let rust_required = !takes(&with(field, None));
        assert_eq!(
            published_required, rust_required,
            "CONTRACT {label}.{field}: required in the document {published_required}, in Rust {rust_required}"
        );
        let types = types_of(doc, &format!("{label}.{field}"), property);
        let published_null = types.iter().any(|ty| ty == "null");
        let rust_null = takes(&with(field, Some(Value::Null)));
        if published_required {
            assert_eq!(
                published_null, rust_null,
                "CONTRACT {label}.{field}: nullable in the document {published_null}, in Rust {rust_null}"
            );
        } else {
            assert!(
                !published_null || rust_null,
                "CONTRACT {label}.{field}: the document allows null, Rust refuses it"
            );
        }
        if types.len() == ANY_JSON.len() {
            for ty in ANY_JSON {
                assert!(
                    takes(&with(field, Some(one_of(ty)))),
                    "CONTRACT {label}.{field}: published as any JSON value, Rust refuses {ty}"
                );
            }
            continue;
        }
        for ty in types.iter().filter(|ty| *ty != "null") {
            assert!(
                !takes(&with(field, Some(other_than(ty)))),
                "CONTRACT {label}.{field}: published as {ty}, Rust takes another type"
            );
        }
    }
}

/// Compares a published string enum with every value of the Rust enum.
fn check_enum(
    doc: &Value,
    label: &str,
    schema: &Value,
    rust: &[Value],
    takes: &dyn Fn(&Value) -> bool,
) {
    let schema = resolve(doc, schema);
    let published: BTreeSet<&str> = schema["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("CONTRACT {label}: the published schema is an enum"))
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let rust: BTreeSet<&str> = rust.iter().filter_map(Value::as_str).collect();
    assert_eq!(
        published, rust,
        "CONTRACT {label}: published values, Rust values"
    );
    for value in &published {
        assert!(takes(&json!(value)), "CONTRACT {label}: Rust takes {value}");
    }
    assert!(
        !takes(&json!("not-a-published-value")),
        "CONTRACT {label}: closed"
    );
}

/// Every Rust variant, written as the wire writes it. The matches fail to compile when a
/// variant is added, so the list cannot fall behind.
fn wire<T: serde::Serialize>(values: &[T]) -> Vec<Value> {
    values
        .iter()
        .map(|value| serde_json::to_value(value).expect("encodes"))
        .collect()
}

fn token_types() -> Vec<Value> {
    let all = [TokenType::Bearer];
    for value in all {
        match value {
            TokenType::Bearer => {}
        }
    }
    wire(&all)
}

fn task_target_kinds() -> Vec<Value> {
    let all = [TaskTargetKind::Task];
    for value in all {
        match value {
            TaskTargetKind::Task => {}
        }
    }
    wire(&all)
}

fn operation_statuses() -> Vec<Value> {
    use OperationStatus::{Cancelled, Failed, Queued, Running, Succeeded};
    let all = [Queued, Running, Succeeded, Failed, Cancelled];
    for value in all {
        match value {
            Queued | Running | Succeeded | Failed | Cancelled => {}
        }
    }
    wire(&all)
}

#[test]
fn published_session_schemas_match_the_rust_wire_types() {
    let doc = document();
    let answers = fixture("conn-session.json");
    let data = |case: &str| answers[case]["answer"]["data"].clone();

    // ConnHeldSession: the 200's `data`.
    let held = data("held");
    check_object(
        &doc,
        "ConnHeldSession",
        &reference("schemas", "ConnHeldSession"),
        &held,
        &accepts::<HeldSession>,
    );
    check_enum(
        &doc,
        "ConnHeldSession.token_type",
        &component(&doc, "schemas", "ConnHeldSession")["properties"]["token_type"],
        &token_types(),
        &|value| {
            accepts::<HeldSession>(&{
                let mut held = held.clone();
                held["token_type"] = value.clone();
                held
            })
        },
    );

    // Operation: the 202's and operation-show's `data`, with one reported phase and the task it is about.
    let phase = json!({"phase": "hold", "state": "done", "seconds": 0.5});
    let mut operation = data("succeeded");
    operation["progress"] = json!([phase]);
    let task = json!({"type": "task", "id": 1684, "name": "ABC-12", "title": "t"});
    operation["target"] = task.clone();
    check_object(
        &doc,
        "Operation",
        &reference("schemas", "Operation"),
        &operation,
        &accepts::<OperationRecord>,
    );
    check_enum(
        &doc,
        "OperationStatus",
        &reference("schemas", "OperationStatus"),
        &operation_statuses(),
        &|value| accepts::<OperationStatus>(value),
    );
    let progress = &component(&doc, "schemas", "Operation")["properties"]["progress"];
    assert_eq!(
        progress["type"], "array",
        "CONTRACT Operation.progress: an array"
    );
    check_object(
        &doc,
        "Operation.progress[]",
        &progress["items"],
        &phase,
        &accepts::<ProgressPhase>,
    );
    check_object(
        &doc,
        "TaskTarget",
        &reference("schemas", "TaskTarget"),
        &task,
        &accepts::<TaskTarget>,
    );
    check_enum(
        &doc,
        "TaskTarget.type",
        &component(&doc, "schemas", "TaskTarget")["properties"]["type"],
        &task_target_kinds(),
        &|value| accepts::<TaskTargetKind>(value),
    );
    // A phase state is the node's label: published as an open string, read as any label.
    let state = &progress["items"]["properties"]["state"];
    assert!(
        state.get("enum").is_none(),
        "CONTRACT Operation.progress[].state: an open string"
    );
    for label in ["done", "paused"] {
        let mut odd = phase.clone();
        odd["state"] = json!(label);
        assert!(
            accepts::<ProgressPhase>(&odd),
            "CONTRACT Operation.progress[].state: Rust reads {label}"
        );
    }
    assert_eq!(
        *component(&doc, "schemas", "OperationEnvelope"),
        published_schema(Schema::Data("Operation")),
        "CONTRACT OperationEnvelope: `{{\"data\": Operation}}`"
    );

    // ErrorResponse: every refusal's body, with optional details.
    let mut error = answers["session_failed"]["answer"].clone();
    error["error"]["details"] = json!({"serving_node": {"name": "dev"}});
    check_object(
        &doc,
        "ErrorResponse",
        &reference("schemas", "ErrorResponse"),
        &error,
        &accepts::<ErrorBody>,
    );
    let detail = &component(&doc, "schemas", "ErrorResponse")["properties"]["error"];
    check_object(
        &doc,
        "ErrorResponse.error",
        detail,
        &error["error"],
        &|value| accepts::<ErrorBody>(&json!({ "error": value })),
    );
}

/// `ConnMe`, `GET /conn/me`'s `data`, against the published component, with its profile inline.
#[test]
fn published_conn_me_schema_matches_the_rust_wire_type() {
    let doc = document();
    let text = std::fs::read_to_string(format!("{ROOT}/../../../../../contracts/conn-me.json"))
        .expect("contracts/conn-me.json");
    let fixture: Value = serde_json::from_str(&text).expect("the fixture is JSON");
    let bound = fixture["bound"]["data"].clone();
    assert!(
        accepts::<ConnMe>(&fixture["unbound"]["data"]),
        "CONTRACT ConnMe: the Rust type takes the unbound node"
    );
    check_object(
        &doc,
        "ConnMe",
        &reference("schemas", "ConnMe"),
        &bound,
        &accepts::<ConnMe>,
    );
    check_object(
        &doc,
        "ConnMe.profile",
        &component(&doc, "schemas", "ConnMe")["properties"]["profile"],
        &bound["profile"],
        &|profile| {
            let mut me = bound.clone();
            me["profile"] = profile.clone();
            accepts::<ConnMe>(&me)
        },
    );
}
