//! Generates MCP inputs from OpenAPI.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Map, Value, json};

fn main() {
    let docs = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs");
    println!(
        "cargo::rerun-if-changed={}",
        docs.join("openapi.json").display()
    );

    let openapi: Value = serde_json::from_str(
        &std::fs::read_to_string(docs.join("openapi.json")).expect("read docs/openapi.json"),
    )
    .expect("docs/openapi.json is JSON");
    let dest = std::env::var_os("OUT_DIR").expect("Cargo provides OUT_DIR");
    let dest = Path::new(&dest);
    std::fs::write(dest.join("mcp_inputs.rs"), mcp_inputs(&openapi)).expect("write mcp_inputs.rs");
}

fn mcp_inputs(openapi: &Value) -> String {
    let mut out = String::from("static INPUTS: &[RouteInput] = &[\n");
    for (path, item) in openapi["paths"].as_object().expect("OpenAPI paths") {
        for (method, operation) in item.as_object().expect("OpenAPI path item") {
            if operation["operationId"].as_str().is_none() {
                continue;
            }
            let request = &operation["requestBody"];
            let request = request
                .get("$ref")
                .map_or(request, |uri| reference(openapi, uri));
            let body = &request["content"]["application/json"]["schema"];
            let body = body.get("$ref").map_or(body, |uri| reference(openapi, uri));
            if !request.is_null() && body["type"] != "object" {
                // Binary and protocol endpoints have no flat MCP input.
                continue;
            }
            let mut properties = body["properties"].as_object().cloned().unwrap_or_default();
            let mut required: BTreeSet<_> = strings(&body["required"]).map(str::to_owned).collect();
            let parameters = parameters(openapi, item, operation);
            let documented_path_parameters: BTreeSet<_> = path
                .split('/')
                .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
                .collect();
            assert_eq!(
                documented_path_parameters,
                parameters
                    .keys()
                    .filter_map(|&(location, name)| (location == "path").then_some(name))
                    .collect(),
                "{method} {path} must document every path parameter",
            );
            let mut route_path = path.clone();
            let mut path_parameters = Vec::new();
            let mut query_parameters = Vec::new();
            let mut body_aliases = Vec::new();
            for parameter in parameters.values() {
                let name = mcp_argument(parameter);
                if let Some(schema) = properties.remove(name) {
                    // Keep the path or query argument name when the body has the same field.
                    let argument = format!("body_{name}");
                    assert!(
                        !parameters
                            .values()
                            .any(|parameter| mcp_argument(parameter) == argument)
                            && properties.insert(argument.clone(), schema).is_none(),
                        "{method} {path} already uses the generated argument {argument}",
                    );
                    if required.remove(name) {
                        required.insert(argument.clone());
                    }
                    body_aliases.push((argument, name));
                }
            }
            for ((location, documented_name), parameter) in parameters {
                let name = mcp_argument(parameter);
                if location == "path" {
                    if name != documented_name {
                        route_path = route_path
                            .replace(&format!("{{{documented_name}}}"), &format!("{{{name}}}"));
                    }
                    path_parameters.push(name);
                } else {
                    query_parameters.push(name);
                }
                if parameter["required"] == true {
                    required.insert(name.to_owned());
                } else {
                    assert_ne!(location, "path", "{method} {path} must require {name}");
                }
                let mut schema = resolve_refs(openapi, &parameter["schema"]);
                let fields = schema
                    .as_object_mut()
                    .unwrap_or_else(|| panic!("{method} {path} parameter {name} has no schema"));
                for key in ["description", "example"] {
                    if let Some(value) = parameter.get(key) {
                        fields.entry(key).or_insert_with(|| value.clone());
                    }
                }
                assert!(
                    properties.insert(name.to_owned(), schema).is_none(),
                    "{method} {path} uses {name} in multiple argument locations",
                );
            }
            assert!(
                required.iter().all(|name| properties.contains_key(name)),
                "{method} {path} requires an undefined argument",
            );
            let mut schema = body.as_object().cloned().unwrap_or_default();
            schema.remove("example");
            schema.remove("examples");
            schema.insert("type".into(), json!("object"));
            schema.insert("properties".into(), json!(properties));
            schema.insert("required".into(), json!(required));
            schema
                .entry("additionalProperties")
                .or_insert_with(|| json!(!body.is_null()));
            if let Some(min) = body["minProperties"].as_u64() {
                schema.insert(
                    "minProperties".into(),
                    json!(min + path_parameters.len() as u64),
                );
            }
            let method = method.to_uppercase();
            let body = if body.is_null() {
                String::from("None")
            } else {
                format!("Some(&{body_aliases:?})")
            };
            let schema = resolve_refs(openapi, &Value::Object(schema));
            check_array_items(&schema, &format!("{method} {route_path}"));
            writeln!(
                out,
                "    RouteInput {{ key: ({method:?}, {route_path:?}), input: ToolInput {{ path: &{path_parameters:?}, query: &{query_parameters:?}, body: {body}, schema: || json!({}) }} }},",
                rust_json(&schema),
            )
            .expect("write MCP input to string");
        }
    }
    out.push_str("];\n");
    out
}

/// An OpenAPI path label can differ from the router's existing MCP argument name.
fn check_array_items(schema: &Value, path: &str) {
    match schema {
        Value::Object(fields) => {
            let kind = &schema["type"];
            if kind == "array"
                || kind
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "array"))
            {
                assert!(
                    fields.get("items").is_some_and(|items| !items.is_null()),
                    "generated MCP schema {path} declares an array without items"
                );
            }
            for (field, child) in fields {
                check_array_items(child, &format!("{path}/{field}"));
            }
        }
        Value::Array(values) => {
            for (index, child) in values.iter().enumerate() {
                check_array_items(child, &format!("{path}/{index}"));
            }
        }
        _ => {}
    }
}

fn mcp_argument(parameter: &Value) -> &str {
    parameter["x-mcp-argument"]
        .as_str()
        .or_else(|| parameter["name"].as_str())
        .expect("OpenAPI parameter name")
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|value| value.as_str().expect("OpenAPI required fields are strings"))
}

fn parameters<'a>(
    openapi: &'a Value,
    item: &'a Value,
    operation: &'a Value,
) -> BTreeMap<(&'a str, &'a str), &'a Value> {
    let mut parameters = BTreeMap::new();
    // An operation's parameter overrides the same parameter at the path level.
    for source in [item, operation] {
        for parameter in source["parameters"].as_array().into_iter().flatten() {
            let parameter = parameter
                .get("$ref")
                .map_or(parameter, |value| reference(openapi, value));
            let location = parameter["in"]
                .as_str()
                .expect("OpenAPI parameter location");
            if matches!(location, "path" | "query") {
                let name = parameter["name"].as_str().expect("OpenAPI parameter name");
                parameters.insert((location, name), parameter);
            }
        }
    }
    parameters
}

fn reference<'a>(openapi: &'a Value, value: &Value) -> &'a Value {
    let uri = value.as_str().expect("OpenAPI reference string");
    uri.strip_prefix('#')
        .and_then(|pointer| openapi.pointer(pointer))
        .unwrap_or_else(|| panic!("unresolved local OpenAPI reference {uri}"))
}

fn resolve_refs(openapi: &Value, value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut resolved = match object.get("$ref") {
                Some(uri) => match resolve_refs(openapi, reference(openapi, uri)) {
                    Value::Object(schema) => schema,
                    _ => panic!("OpenAPI reference {uri} must name an object"),
                },
                None => Map::new(),
            };
            for (key, value) in object.iter().filter(|(key, _)| *key != "$ref") {
                resolved.insert(key.clone(), resolve_refs(openapi, value));
            }
            Value::Object(resolved)
        }
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| resolve_refs(openapi, value))
                .collect(),
        ),
        _ => value.clone(),
    }
}

/// Render tokens for `json!` with Rust string escaping, so the Gateway never parses schema JSON.
fn rust_json(value: &Value) -> String {
    match value {
        Value::String(value) => format!("{value:?}"),
        Value::Array(values) => {
            let items = values.iter().map(rust_json).collect::<Vec<_>>().join(", ");
            format!("[{items}]")
        }
        Value::Object(fields) => {
            let items = fields
                .iter()
                .map(|(key, value)| format!("{key:?}: {}", rust_json(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{items}}}")
        }
        Value::Number(n) => {
            if let Some(u) = n.as_u64()
                && u > i32::MAX as u64
            {
                format!("{u}_u64")
            } else if let Some(i) = n.as_i64()
                && !(i64::from(i32::MIN)..=i64::from(i32::MAX)).contains(&i)
            {
                format!("{i}_i64")
            } else {
                n.to_string()
            }
        }
        _ => value.to_string(),
    }
}
