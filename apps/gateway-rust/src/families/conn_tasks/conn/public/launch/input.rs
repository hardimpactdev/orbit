use laravel::axum::http::{HeaderMap, StatusCode};
use serde::de::{Deserializer as _, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json, value::RawValue};
use uuid::Uuid;

use crate::activity_http::{Answer, error};
use crate::php_json::decimal_value;

const FIELDS: &[&str] = &[
    "expected_profile_id",
    "expected_node_id",
    "project_id",
    "workspace_id",
    "target",
    "prompt",
    "model_selection",
    "runtime_mode",
    "interaction_mode",
    "source",
    "command_id",
    "thread_id",
    "message_id",
];

pub(super) struct Input {
    pub(super) launch: String,
    pub(super) caller: i64,
    pub(super) profile: i64,
    pub(super) project: i64,
    pub(super) workspace: Option<String>,
    pub(super) target: Target,
    pub(super) source: String,
    pub(super) private_request: String,
    pub(super) model_selection_bytes: usize,
}

pub(super) enum Target {
    Existing(i64),
    New(String),
}

const UNSAFE_NUMBER: &str = "Request numbers must be finite, within the JavaScript safe integer range, and preserve their value.";
const INVALID_JSON: &str = "The request must be a valid JSON object without duplicate keys.";

fn checked_number(token: &str) -> Option<Value> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    if !token.contains(['.', 'e', 'E']) {
        let n = token.parse::<i64>().ok()?;
        return ((-MAX_SAFE..=MAX_SAFE).contains(&n)).then(|| json!(n));
    }
    let value = token.parse::<f64>().ok()?;
    let number = serde_json::Number::from_f64(value)?;
    let original = decimal_value(token)?;
    (value.abs() <= MAX_SAFE as f64 && decimal_value(&number.to_string())? == original)
        .then_some(Value::Number(number))
}

// Read each scalar from its original token. Decoding the object into Value first
// would discard duplicate keys and can round numbers before validation.
struct StrictJson(usize);

impl StrictJson {
    fn value(self, raw: &RawValue) -> Result<Value, serde_json::Error> {
        let token = raw.get();
        match token.as_bytes()[0] {
            b'{' | b'[' if self.0 >= 24 => Err(serde_json::Error::custom("JSON depth limit")),
            b'{' => serde_json::Deserializer::from_str(token).deserialize_map(self),
            b'[' => serde_json::Deserializer::from_str(token).deserialize_seq(self),
            b'-' | b'0'..=b'9' => {
                checked_number(token).ok_or_else(|| serde_json::Error::custom(UNSAFE_NUMBER))
            }
            _ => serde_json::from_str(token),
        }
    }
}

impl<'de> Visitor<'de> for StrictJson {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON without duplicate keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some((key, raw)) = source.next_entry::<String, &RawValue>()? {
            let value = StrictJson(self.0 + 1)
                .value(raw)
                .map_err(A::Error::custom)?;
            if fields.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate key"));
            }
        }
        Ok(Value::Object(fields))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut source: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(raw) = source.next_element::<&RawValue>()? {
            items.push(
                StrictJson(self.0 + 1)
                    .value(raw)
                    .map_err(A::Error::custom)?,
            );
        }
        Ok(Value::Array(items))
    }
}

fn object_contains(value: &Value, fields: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.keys().all(|key| fields.contains(&key.as_str())))
}

fn branch_name(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['-', '/'])
        && !value.starts_with("refs/")
        && !value.ends_with(['/', '.'])
        && value != "@"
        && !value.contains("..")
        && !value.contains("@{")
        && !value
            .bytes()
            .any(|byte| byte <= b' ' || byte == 127 || b"~^:?*[\\".contains(&byte))
        && value.split('/').all(|segment| {
            !segment.is_empty() && !segment.starts_with('.') && !segment.ends_with(".lock")
        })
}

fn instance_name(value: &str) -> bool {
    let edge = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    (1..=63).contains(&value.len())
        && value.as_bytes().first().is_some_and(|&byte| edge(byte))
        && value.as_bytes().last().is_some_and(|&byte| edge(byte))
        && value.bytes().all(|byte| edge(byte) || byte == b'-')
}

pub(super) fn validation(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

pub(super) fn parse(headers: &HeaderMap, bytes: &[u8]) -> Result<Input, Answer> {
    let mut body = serde_json::from_slice::<&RawValue>(bytes)
        .and_then(|raw| StrictJson(0).value(raw))
        .map_err(|reason| {
            let message = if reason.to_string().starts_with(UNSAFE_NUMBER) {
                UNSAFE_NUMBER
            } else {
                INVALID_JSON
            };
            validation(json!({"body": [message]}))
        })?;
    if !object_contains(&body, FIELDS) {
        return Err(validation(
            json!({"body": ["The request must be a JSON object with supported launch fields."]}),
        ));
    }
    let mut errors = Map::new();
    let mut add = |field: &str, message: &str| {
        let values = errors.entry(field).or_insert_with(|| json!([]));
        values
            .as_array_mut()
            .expect("validation messages")
            .push(json!(message));
    };

    let keys = headers
        .get_all("idempotency-key")
        .iter()
        .collect::<Vec<_>>();
    let launch = match keys.as_slice() {
        [value] => value.to_str().ok().unwrap_or_default(),
        _ => "",
    };
    if launch.is_empty() {
        add("Idempotency-Key", "The idempotency-key field is required.");
    } else if Uuid::parse_str(launch).is_err() || launch.len() != 36 {
        add(
            "Idempotency-Key",
            "The idempotency-key field must be a valid UUID.",
        );
    }
    for (field, label) in [
        ("expected_profile_id", "expected profile id"),
        ("expected_node_id", "expected node id"),
        ("project_id", "project id"),
    ] {
        if body.get(field).is_none_or(Value::is_null) {
            add(field, &format!("The {label} field is required."));
        } else if !body[field].is_i64() {
            add(field, &format!("The {label} field must be an integer."));
        } else if body[field].as_i64().is_some_and(|id| id < 1) {
            add(field, &format!("The {label} field must be at least 1."));
        }
    }
    if !body["workspace_id"].is_null() {
        match body["workspace_id"].as_str() {
            Some("") => add(
                "workspace_id",
                "The workspace id field must be at least 1 character.",
            ),
            Some(value) if value.chars().count() > 100 => add(
                "workspace_id",
                "The workspace id field must not be greater than 100 characters.",
            ),
            Some(_) => (),
            None => add("workspace_id", "The workspace id field must be a string."),
        }
    }
    let target = &body["target"];
    if target.is_null() || target.as_object().is_some_and(Map::is_empty) {
        add("target", "The target field is required.");
    } else if !object_contains(target, &["kind", "name", "branch", "instance_id"]) {
        add("target", "The target field must be an array.");
    }
    let kind = target["kind"].as_str();
    if target.is_object() {
        match kind {
            Some("existing") => {
                if target["instance_id"].is_null() {
                    add(
                        "target.instance_id",
                        "The target.instance id field is required when target.kind is existing.",
                    );
                } else if !target["instance_id"].is_i64() {
                    add(
                        "target.instance_id",
                        "The target.instance id field must be an integer.",
                    );
                } else if target["instance_id"].as_i64().is_some_and(|id| id < 1) {
                    add(
                        "target.instance_id",
                        "The target.instance id field must be at least 1.",
                    );
                }
            }
            Some("new") => match target["name"].as_str() {
                Some(name) if instance_name(name) => (),
                Some(name) if name.len() > 63 => add(
                    "target.name",
                    "The target.name field must not be greater than 63 characters.",
                ),
                Some(name) if !name.is_empty() => {
                    add("target.name", "The target.name field format is invalid.")
                }
                _ if target["name"].is_null() || target["name"] == "" => {
                    add("target.name", "The target.name field is required.")
                }
                _ => add("target.name", "The target.name field must be a string."),
            },
            None if target["kind"].is_null() => {
                add("target.kind", "The target.kind field is required.")
            }
            _ => add("target.kind", "The selected target.kind is invalid."),
        }
    }
    match body.get("prompt") {
        None => add("prompt", "The prompt field must be present."),
        Some(value) if !value.is_string() => add("prompt", "The prompt field must be a string."),
        _ => (),
    }
    if let Some(model) = body.get("model_selection")
        && !model.is_object()
        && !model.is_array()
    {
        add(
            "model_selection",
            "The model selection field must be an array.",
        );
    }
    for (field, label, values, required) in [
        (
            "runtime_mode",
            "runtime mode",
            &[
                "approval-required",
                "auto-accept-edits",
                "auto",
                "full-access",
            ][..],
            false,
        ),
        (
            "interaction_mode",
            "interaction mode",
            &["default", "plan"][..],
            false,
        ),
        ("source", "source", &["web", "mobile"][..], true),
    ] {
        if required || body.get(field).is_some() {
            if body[field].is_null() || body[field] == "" {
                add(field, &format!("The {label} field is required."));
            } else if !body[field]
                .as_str()
                .is_some_and(|value| values.contains(&value))
            {
                add(field, &format!("The selected {label} is invalid."));
            }
        }
    }
    for (field, label) in [
        ("command_id", "command id"),
        ("thread_id", "thread id"),
        ("message_id", "message id"),
    ] {
        if body[field].is_null() || body[field] == "" {
            add(field, &format!("The {label} field is required."));
        } else if !body[field]
            .as_str()
            .is_some_and(|value| value.len() == 36 && Uuid::parse_str(value).is_ok())
        {
            add(field, &format!("The {label} field must be a valid UUID."));
        }
    }
    if body["prompt"] == "" {
        add("prompt", "The first message must contain text.");
    }
    if kind == Some("existing") {
        for field in ["name", "branch"] {
            if target.get(field).is_some() {
                add(
                    &format!("target.{field}"),
                    "This field is not allowed on an existing target.",
                );
            }
        }
    } else if target.get("instance_id").is_some() {
        add(
            "target.instance_id",
            "This field is not allowed on a new target.",
        );
    }
    if !target["branch"].is_null() {
        let branch = &target["branch"];
        if !object_contains(branch, &["mode", "from", "name"]) {
            add("target.branch", "The target.branch field must be an array.");
        }
        match branch["mode"].as_str() {
            Some(mode @ ("new" | "existing")) => {
                let (field, forbidden) = if mode == "new" {
                    ("from", "name")
                } else {
                    ("name", "from")
                };
                if !branch[field].as_str().is_some_and(branch_name) {
                    add(
                        &format!("target.branch.{field}"),
                        "A short Git branch name without refs/ is required.",
                    );
                }
                if branch.get(forbidden).is_some() {
                    add("target.branch", "This field is not allowed in this mode.");
                }
                if mode == "new"
                    && target["name"]
                        .as_str()
                        .is_some_and(|name| !branch_name(name))
                {
                    add("target.name", "The derived Git branch name is invalid.");
                }
            }
            _ => add("target.branch.mode", "Choose a branch mode."),
        }
    }
    if let Some(model) = body.get("model_selection") {
        if !model.is_object() {
            add("model_selection", "The model selection must be an object.");
        } else if !model["model"]
            .as_str()
            .is_some_and(|name| !name.trim().is_empty())
        {
            add("model_selection.model", "The model name is required.");
        } else if model
            .get("instanceId")
            .or_else(|| model.get("provider"))
            .is_some_and(|provider| {
                !provider.as_str().is_some_and(|value| {
                    (1..=64).contains(&value.len())
                        && value.as_bytes()[0].is_ascii_alphabetic()
                        && value
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            })
        {
            add(
                "model_selection.instanceId",
                "The provider instance ID is invalid.",
            );
        } else if !model["options"].is_null()
            && !model["options"].is_object()
            && !model["options"].as_array().is_some_and(|options| {
                options.iter().all(|option| {
                    option["id"]
                        .as_str()
                        .is_some_and(|id| !id.trim().is_empty())
                        && (option["value"].is_boolean()
                            || option["value"]
                                .as_str()
                                .is_some_and(|value| !value.trim().is_empty()))
                })
            })
        {
            add("model_selection.options", "The model options are invalid.");
        }
    }
    if !errors.is_empty() {
        return Err(validation(Value::Object(errors)));
    }
    let target = match kind {
        Some("new") => Target::New(target["name"].as_str().unwrap().to_owned()),
        _ => Target::Existing(target["instance_id"].as_i64().unwrap()),
    };
    body.as_object_mut()
        .unwrap()
        .entry("workspace_id")
        .or_insert(Value::Null);
    if matches!(target, Target::New(_)) {
        body["target"]
            .as_object_mut()
            .unwrap()
            .entry("branch")
            .or_insert(Value::Null);
    }
    Ok(Input {
        launch: launch.to_owned(),
        caller: body["expected_node_id"].as_i64().unwrap(),
        profile: body["expected_profile_id"].as_i64().unwrap(),
        project: body["project_id"].as_i64().unwrap(),
        workspace: body["workspace_id"].as_str().map(str::to_owned),
        target,
        source: body["source"].as_str().unwrap().to_owned(),
        private_request: crate::php_json::encode_preserving_fractions(&body),
        model_selection_bytes: body.get("model_selection").map_or(0, |model| {
            crate::php_json::encode_preserving_fractions(model).len()
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_option_numbers_must_survive_encoding_before_fingerprinting() {
        let id = Uuid::new_v4().to_string();
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", id.parse().unwrap());
        let request = json!({
            "expected_profile_id":1, "expected_node_id":2, "project_id":3,
            "target":{"kind":"existing","instance_id":4}, "prompt":"quoted \"1e-400\"",
            "source":"web", "command_id":id, "thread_id":id, "message_id":id,
            "model_selection":{"model":"fixture","options":{"1e-400":["TOKEN"]}}
        })
        .to_string();
        let parse_number =
            |token: &str| parse(&headers, request.replace("\"TOKEN\"", token).as_bytes());
        for token in [
            "1e-400",
            "9007199254740991.1",
            "0.10000000000000001",
            "1000000000000000.3",
            "1e400",
            "9223372036854775808",
        ] {
            let (status, body, _) = parse_number(token).err().expect(token);
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(body["error"]["details"]["body"], json!([UNSAFE_NUMBER]));
        }
        let stored = |token| parse_number(token).unwrap().private_request;
        assert_eq!(stored("9007199254740991.0"), stored("90071992547409910e-1"));
        assert_eq!(stored("0.125"), stored("1250e-4"));
        assert_eq!(stored("0e-400"), stored("0.0"));
        assert_eq!(stored("-0"), stored("0"));
        assert!(stored("1000000000000000.2").contains("1000000000000000.2"));
    }
}
