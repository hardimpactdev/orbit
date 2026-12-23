//! The document's component schemas derived from the wire types.
//!
//! `schemars` derives each schema under the Serialize contract, because the document describes
//! what the Gateway sends: a field the Gateway always writes is `required`, `null` included, and a
//! field it skips is optional. [`components`] then applies the document's conventions, so the
//! derived bytes read like the rest of the document:
//!
//! - A description is rustdoc prose: a single line break joins with a space.
//! - A string enum lists its values (`enum`); the variants' rustdoc stays in Rust.
//! - Rust's numeric widths (`format: "uint64"`, `"double"`, and the `minimum: 0` of an unsigned
//!   integer) are not wire facts and are dropped.
//! - A `$ref` repeats no description its component already has.
//! - Keys follow one order ([`KEY_ORDER`]), then the order `schemars` wrote them.

use schemars::generate::{Contract, SchemaSettings};
use serde_json::{Map, Value};

/// Where the document keeps its schemas, as a `$ref` prefix.
pub(crate) const SCHEMAS_REF: &str = "#/components/schemas/";

/// The order of a schema object's keys. Others follow, as written.
const KEY_ORDER: [&str; 11] = [
    "$ref",
    "oneOf",
    "type",
    "format",
    "enum",
    "const",
    "required",
    "properties",
    "additionalProperties",
    "description",
    "items",
];

/// Numeric formats that name a Rust width, not a wire format.
const WIDTH_FORMATS: [&str; 12] = [
    "int8", "int16", "int32", "int64", "int", "uint8", "uint16", "uint32", "uint64", "uint",
    "float", "double",
];

/// Every component schema the wire types derive, by name, in the order they were derived.
pub fn components() -> Map<String, Value> {
    let mut settings = SchemaSettings::draft2020_12();
    settings.definitions_path = "/components/schemas".into();
    settings.meta_schema = None;
    settings.contract = Contract::Serialize;
    let mut generator = settings.into_generator();
    // The shared components first, then the Hub's: the order they were always derived in.
    orbit_gateway_operations::schema::register(&mut generator);
    orbit_hub_operations::schema::register(&mut generator);
    let mut derived = generator.take_definitions(true);
    for schema in derived.values_mut() {
        normalize(schema);
    }
    let described: Map<String, Value> = derived
        .iter()
        .filter_map(|(name, s)| Some((name.clone(), s.get("description")?.clone())))
        .collect();
    for schema in derived.values_mut() {
        drop_repeated_descriptions(schema, &described);
    }
    derived
}

/// The task routes still own their surrounding schema by hand.
pub(crate) fn hub_task_state() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.contract = Contract::Serialize;
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<orbit_hub_operations::task::HubTaskState>()
        .to_value();
    normalize(&mut schema);
    schema
}

/// An ordered list on the task or its check evidence.
pub(crate) fn task_list<T: schemars::JsonSchema>() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.contract = Contract::Serialize;
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<Vec<T>>()
        .to_value();
    normalize(&mut schema);
    schema
}

/// Writes share the read model's fields, with progress reserved for receipts.
/// The validation contract uses omitted optional members, never explicit nulls.
pub(crate) fn objective_input() -> Value {
    use serde_json::json;
    let mut schema = task_list::<orbit_hub_operations::task::TaskObjective>()["items"].take();
    schema["required"] = json!(["id", "position", "title"]);
    let fields = &mut schema["properties"];
    fields["id"]["pattern"] = json!("^[a-z0-9]+(-[a-z0-9]+)*$");
    fields["id"]["maxLength"] = json!(64);
    fields["position"]["minimum"] = json!(1);
    fields["position"]["maximum"] = json!(u32::MAX);
    for name in [
        "title",
        "area",
        "verify_command",
        "verify_note",
        "directory",
    ] {
        fields[name]["type"] = json!("string");
        fields[name]["pattern"] = json!(r"\S");
    }
    fields["checked"] = json!({"type":"boolean","const":false});
    schema["anyOf"] = json!([{"required":["verify_command"]},{"required":["verify_note"]}]);
    schema["dependentRequired"] = json!({"directory":["verify_command"]});
    schema
}

/// `delivery_revisions` on the task GET: a list of the inlined
/// [`orbit_hub_operations::task::TaskDeliveryRevision`] schema, like [`hub_task_state`].
pub(crate) fn delivery_revisions() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.contract = Contract::Serialize;
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let revision = settings
        .into_generator()
        .into_root_schema_for::<orbit_hub_operations::task::TaskDeliveryRevision>()
        .to_value();
    let mut schema = serde_json::json!({
        "type": "array",
        "description": "Only on `task:show` (`GET /api/v1/tasks/{task}`) and its MCP tool for a top-level task, never on \
            a subtask, `task:list` rows or a broadcast. Each published revision of the task, oldest first, with its \
            delivery stages; empty before the first publication. Read from the Gateway's records only.",
        "items": revision,
    });
    normalize(&mut schema);
    schema
}

/// Applies the conventions to `schema` and every schema inside it.
fn normalize(schema: &mut Value) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = object.get_mut(key) {
            normalize(inner);
        }
    }
    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        properties.values_mut().for_each(normalize);
    }
    if let Some(variants) = object.shift_remove("anyOf") {
        object.insert("oneOf".into(), variants);
    }
    if let Some(Value::Array(variants)) = object.get_mut("oneOf") {
        variants.iter_mut().for_each(normalize);
    }
    if let Some(Value::String(description)) = object.get_mut("description") {
        *description = join_lines(description);
    }
    collapse_string_enum(object);
    if let Some(format) = object.get("format").and_then(Value::as_str)
        && WIDTH_FORMATS.contains(&format)
    {
        let unsigned = format.starts_with("uint");
        let max_width = match format {
            "uint8" => Some(u64::from(u8::MAX)),
            "uint16" => Some(u64::from(u16::MAX)),
            "uint32" => Some(u64::from(u32::MAX)),
            _ => None,
        };
        object.shift_remove("format");
        if unsigned && object.get("minimum") == Some(&Value::from(0)) {
            object.shift_remove("minimum");
        }
        if let Some(limit) = max_width
            && object.get("maximum") == Some(&Value::from(limit))
        {
            object.shift_remove("maximum");
        }
    }
    // Reader-side `#[serde(default)]` values are not wire facts under `Contract::Serialize`.
    object.shift_remove("default");
    order_keys(object);
}

/// Rustdoc's wrapped lines as one paragraph; a blank line still separates paragraphs.
fn join_lines(text: &str) -> String {
    text.split("\n\n")
        .map(|paragraph| paragraph.split('\n').collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `oneOf: [{type: string, const: v, description?}, ...]` becomes `type: string, enum: [v, ...]`.
fn collapse_string_enum(object: &mut Map<String, Value>) {
    let Some(Value::Array(variants)) = object.get("oneOf") else {
        return;
    };
    let values: Option<Vec<Value>> = variants
        .iter()
        .map(|v| {
            let v = v.as_object()?;
            let only = v
                .keys()
                .all(|k| matches!(k.as_str(), "type" | "const" | "description"));
            (only && v.get("type")? == "string" && v.get("const")?.is_string())
                .then(|| v["const"].clone())
        })
        .collect();
    if let Some(values) = values.filter(|v| !v.is_empty()) {
        object.shift_remove("oneOf");
        object.insert("type".into(), "string".into());
        object.insert("enum".into(), Value::Array(values));
    }
}

fn order_keys(object: &mut Map<String, Value>) {
    let rank = |k: &str| {
        KEY_ORDER
            .iter()
            .position(|o| *o == k)
            .unwrap_or(KEY_ORDER.len())
    };
    let mut entries: Vec<(String, Value)> = std::mem::take(object).into_iter().collect();
    // A stable sort keeps unranked keys in the order they were written.
    entries.sort_by_key(|(k, _)| rank(k));
    object.extend(entries);
}

fn drop_repeated_descriptions(schema: &mut Value, described: &Map<String, Value>) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    let target = object
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix(SCHEMAS_REF));
    if let Some(target) = target
        && object.get("description").is_some()
        && object.get("description") == described.get(target)
    {
        object.shift_remove("description");
    }
    for (key, inner) in object.iter_mut() {
        match key.as_str() {
            "properties" => {
                if let Value::Object(properties) = inner {
                    properties
                        .values_mut()
                        .for_each(|p| drop_repeated_descriptions(p, described));
                }
            }
            "items" | "additionalProperties" => drop_repeated_descriptions(inner, described),
            "oneOf" => {
                if let Value::Array(variants) = inner {
                    variants
                        .iter_mut()
                        .for_each(|v| drop_repeated_descriptions(v, described));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn conventions() {
        let mut s = json!({
            "description": "One\nline.\n\nTwo.",
            "type": "object",
            "properties": {
                "n": { "type": "integer", "format": "uint64", "minimum": 0 },
                "i": { "type": "integer", "format": "int32", "minimum": 0 },
                "s": { "oneOf": [
                    { "type": "string", "const": "a", "description": "A." },
                    { "type": "string", "const": "b" },
                ], "description": "S." },
                "t": { "format": "uuid", "type": "string" },
            },
            "required": ["n"],
        });
        normalize(&mut s);
        assert_eq!(
            s,
            json!({
                "type": "object",
                "required": ["n"],
                "properties": {
                    "n": { "type": "integer" },
                    "i": { "type": "integer", "minimum": 0 },
                    "s": { "type": "string", "enum": ["a", "b"], "description": "S." },
                    "t": { "type": "string", "format": "uuid" },
                },
                "description": "One line.\n\nTwo.",
            })
        );
        let keys: Vec<&String> = s.as_object().into_iter().flat_map(Map::keys).collect();
        assert_eq!(keys, ["type", "required", "properties", "description"]);
    }

    #[test]
    fn a_ref_keeps_a_description_of_its_own() {
        let described = Map::from_iter([("S".to_owned(), json!("Status."))]);
        let mut same = json!({ "$ref": "#/components/schemas/S", "description": "Status." });
        drop_repeated_descriptions(&mut same, &described);
        assert_eq!(same, json!({ "$ref": "#/components/schemas/S" }));
        let mut own = json!({ "$ref": "#/components/schemas/S", "description": "Other." });
        drop_repeated_descriptions(&mut own, &described);
        assert_eq!(own["description"], "Other.");
    }
}
