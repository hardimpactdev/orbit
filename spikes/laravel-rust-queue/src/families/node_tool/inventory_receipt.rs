//! Services projection of the stock Zod receipt schema. Regenerate with
//! z.toJSONSchema(inventory.options[2], {reused: "ref"}) from receipt.ts.
use std::sync::LazyLock;

use serde_json::Value;

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("base_inventory_receipt.json"))
        .expect("inventory receipt schema")
});

pub(super) fn valid(report: &Value) -> bool {
    accepts(&SCHEMA, report)
}

fn accepts(schema: &Value, value: &Value) -> bool {
    if let Some(reference) = schema["$ref"].as_str() {
        return reference
            .strip_prefix('#')
            .and_then(|pointer| SCHEMA.pointer(pointer))
            .is_some_and(|target| accepts(target, value));
    }
    if let Some(variants) = schema["anyOf"].as_array() {
        return variants.iter().any(|variant| accepts(variant, value));
    }
    if schema
        .get("const")
        .is_some_and(|expected| expected != value)
        || schema["enum"]
            .as_array()
            .is_some_and(|choices| !choices.contains(value))
    {
        return false;
    }
    match schema["type"].as_str() {
        Some("object") => value.as_object().is_some_and(|fields| {
            schema["required"].as_array().is_none_or(|required| {
                required
                    .iter()
                    .all(|key| key.as_str().is_some_and(|key| fields.contains_key(key)))
            }) && fields.iter().all(|(key, value)| {
                if let Some(property) = schema["properties"].get(key) {
                    accepts(property, value)
                } else {
                    schema
                        .get("propertyNames")
                        .is_none_or(|names| accepts(names, &Value::String(key.clone())))
                        && schema["additionalProperties"].is_object()
                        && accepts(&schema["additionalProperties"], value)
                }
            })
        }),
        Some("string") => value.as_str().is_some_and(|text| {
            schema["pattern"].as_str().is_none_or(|pattern| {
                let pattern = format!("{}\\z", pattern.trim_end_matches('$'));
                pcre2::bytes::Regex::new(&pattern)
                    .is_ok_and(|regex| regex.is_match(text.as_bytes()).unwrap_or(false))
            })
        }),
        Some("integer") => value.as_i64().is_some_and(|n| {
            schema["minimum"].as_i64().is_none_or(|min| n >= min)
                && schema["exclusiveMinimum"]
                    .as_i64()
                    .is_none_or(|min| n > min)
                && schema["maximum"].as_i64().is_none_or(|max| n <= max)
        }),
        Some("number") => value.is_number(),
        Some("boolean") => value.is_boolean(),
        // Literal branches in the exported schema also carry a type.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    #[test]
    fn rejects_extra_private_fields_and_malformed_public_values() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../swamp/extensions/behaviors/operations/node-base-inventory/services.fixture.json"
        )).unwrap();
        assert!(super::valid(&fixture));
        let mut fixture = fixture;
        fixture["sysctl"]["effective"] = json!({"status":"ok","value":1,"matches_intent":true});
        assert!(super::valid(&fixture));
        for (path, replacement) in [
            ("/captured_at", json!("2026-02-29T12:00:00Z")),
            (
                "/agent_secret_match",
                json!({"status":"ok","match":true,"secret":"opaque"}),
            ),
            ("/powersync", json!({})),
            ("/sysctl/effective/value", json!(2)),
            (
                "/files/~1etc~1orbit~1agent~1secret",
                json!({"status":"ok","owner":"root","group":"root","mode":"0600","type":"regular","digest":"opaque"}),
            ),
        ] {
            let mut changed = fixture.clone();
            *changed.pointer_mut(path).unwrap() = replacement;
            assert!(!super::valid(&changed), "{path}");
        }
    }
}
