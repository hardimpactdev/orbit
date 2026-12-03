//! Strict request bodies for public Schedule operations.

use laravel::axum::http::StatusCode;
use serde_json::{Map, Value};

use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Node,
    Instance,
}

pub struct Create {
    pub target: Target,
    pub target_id: i64,
    pub name: String,
    pub calendar: String,
    pub command: String,
    pub timeout_seconds: i64,
    pub start: bool,
}

pub fn empty(bytes: &[u8]) -> Result<(), Answer> {
    strict_body(bytes, &[], true).map(|_| ())
}

pub fn create(bytes: &[u8]) -> Result<Create, Answer> {
    let fields = strict_body(
        bytes,
        &[
            "target_type",
            "target_id",
            "name",
            "calendar",
            "command",
            "timeout_seconds",
            "start",
        ],
        false,
    )?;
    let mut errors = Map::new();
    let target = match fields.get("target_type") {
        Some(Value::String(value)) if value == "node" => Target::Node,
        Some(Value::String(value)) if value == "instance" => Target::Instance,
        value => {
            let message = if missing(value) {
                "The target type field is required."
            } else {
                "The selected target type is invalid."
            };
            errors.insert("target_type".into(), serde_json::json!([message]));
            Target::Node
        }
    };
    let target_id = integer(&fields, "target_id", None, i64::MAX, &mut errors);
    let name = text(&fields, "name", 63, &mut errors, |value| {
        value.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
    });
    let calendar = text(&fields, "calendar", 255, &mut errors, |value| {
        value.bytes().all(|b| (b' '..=b'~').contains(&b))
    });
    let command = text(&fields, "command", 4096, &mut errors, |value| {
        !value.bytes().any(|b| matches!(b, b'\0' | b'\r' | b'\n'))
    });
    let timeout_seconds = integer(&fields, "timeout_seconds", Some(3600), 86_400, &mut errors);
    let start = match fields.get("start") {
        None => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            errors.insert(
                "start".into(),
                serde_json::json!(["The start field must be true or false."]),
            );
            true
        }
    };
    if !errors.is_empty() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok(Create {
        target,
        target_id,
        name,
        calendar,
        command,
        timeout_seconds,
        start,
    })
}

fn missing(value: Option<&Value>) -> bool {
    value.is_none_or(|value| {
        value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
    })
}

fn text(
    fields: &Map<String, Value>,
    name: &str,
    limit: usize,
    errors: &mut Map<String, Value>,
    valid: impl FnOnce(&str) -> bool,
) -> String {
    let field = fields.get(name);
    let value = field.and_then(Value::as_str);
    let mut messages = Vec::new();
    if missing(field) {
        messages.push(format!("The {name} field is required."));
    } else if let Some(value) = value {
        if value.chars().count() > limit {
            messages.push(format!(
                "The {name} field must not be greater than {limit} characters."
            ));
        }
        if !valid(value) {
            messages.push(format!("The {name} field format is invalid."));
        }
    } else {
        messages.push(format!("The {name} field must be a string."));
    }
    if !messages.is_empty() {
        errors.insert(name.to_owned(), serde_json::json!(messages));
    }
    value.unwrap_or_default().trim().to_owned()
}

fn integer(
    fields: &Map<String, Value>,
    name: &str,
    default: Option<i64>,
    max: i64,
    errors: &mut Map<String, Value>,
) -> i64 {
    let field = fields.get(name);
    if let Some(default) = default
        && field.is_none()
    {
        return default;
    }
    let attribute = name.replace('_', " ");
    let mut messages = Vec::new();
    if default.is_none() && missing(field) {
        messages.push(format!("The {attribute} field is required."));
    } else {
        let numeric = field.and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str()?.trim().parse().ok())
        });
        if numeric.is_none() {
            messages.push(format!("The {attribute} field must be an integer."));
        }
        if numeric.is_some_and(|value| value < 1) {
            messages.push(format!("The {attribute} field must be at least 1."));
        }
        if numeric.is_some_and(|value| value > max) {
            messages.push(format!(
                "The {attribute} field must not be greater than {max}."
            ));
        }
        if field.and_then(Value::as_i64).is_none() {
            messages.push(format!("The {name} field must be an integer."));
        }
    }
    if !messages.is_empty() {
        errors.insert(name.to_owned(), serde_json::json!(messages));
    }
    field.and_then(Value::as_i64).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_create_preserves_command_and_applies_defaults() {
        let input = br#"{"target_type":"node","target_id":3,"name":"daily-job","calendar":"daily","command":"echo  hello"}"#;
        let create = create(input).unwrap();
        assert!(create.target == Target::Node);
        assert_eq!(create.target_id, 3);
        assert_eq!(create.command, "echo  hello");
        assert_eq!(create.timeout_seconds, 3600);
        assert!(create.start);
    }

    #[test]
    fn schedule_bodies_reject_ambiguous_and_non_strict_input() {
        assert!(empty(b"[]").is_ok());
        assert!(empty(br#"{"extra":true}"#).is_err());
        let input = br#"{"target_type":"node","target_id":"3","name":"daily-job","calendar":"daily","command":"echo hello","start":1}"#;
        let (_, body, _) = create(input).err().unwrap();
        assert_eq!(
            body["error"]["details"]["target_id"][0],
            "The target_id field must be an integer."
        );
        assert_eq!(
            body["error"]["details"]["start"][0],
            "The start field must be true or false."
        );
    }
}
