//! Public Process control fields from Laravel-compatible request input.

use laravel::axum::http::StatusCode;
use serde_json::{Value, json};

use crate::activity_http::{Answer, error};

/// Omitted for a host Process. Container removal checks the supplied Instance
/// against the current owner during admission.
pub fn destroy_instance(fields: &Value) -> Result<Option<i64>, Answer> {
    let Some(value) = fields.get("instance") else {
        return Ok(None);
    };
    let id = match value {
        Value::Bool(true) => Some(1),
        Value::Number(number) => number.as_i64().or_else(|| {
            let text = number.as_f64()?.to_string();
            text.parse().ok()
        }),
        Value::String(value) => filter_integer(value),
        _ => None,
    };
    match id {
        Some(id) if id > 0 => Ok(Some(id)),
        Some(_) => Err(invalid(
            "instance",
            "The instance field must be at least 1.",
        )),
        None => Err(invalid(
            "instance",
            "The instance field must be an integer.",
        )),
    }
}

fn filter_integer(value: &str) -> Option<i64> {
    let value = value.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0b']);
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    value.parse().ok()
}

/// Retain the supplied version, including a leading v. The artifact resolver
/// validates it against the Process installation after binding.
pub fn upgrade_version(fields: &Value) -> Result<&str, Answer> {
    let version = match fields.get("version") {
        None | Some(Value::Null) => {
            return Err(invalid("version", "The version field is required."));
        }
        Some(Value::String(value)) if value.trim().is_empty() => {
            return Err(invalid("version", "The version field is required."));
        }
        Some(Value::Array(values)) if values.is_empty() => {
            return Err(invalid("version", "The version field is required."));
        }
        Some(Value::Object(values)) if values.is_empty() => {
            return Err(invalid("version", "The version field is required."));
        }
        Some(Value::String(value)) => value,
        Some(_) => return Err(invalid("version", "The version field must be a string.")),
    };
    if version.chars().count() > 65 {
        return Err(invalid(
            "version",
            "The version field must not be greater than 65 characters.",
        ));
    }
    Ok(version)
}

fn invalid(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field: [message]}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_destroy_instance_uses_laravel_integer_validation() {
        assert_eq!(destroy_instance(&json!({})).unwrap(), None);
        for value in [json!(17), json!("17"), json!("+17"), json!(17.0)] {
            assert_eq!(
                destroy_instance(&json!({"instance": value})).unwrap(),
                Some(17)
            );
        }
        for value in [json!("017"), json!(-1), json!(null), json!(17.25)] {
            assert!(destroy_instance(&json!({"instance": value})).is_err());
        }
    }

    #[test]
    fn process_upgrade_keeps_the_requested_version() {
        assert_eq!(
            upgrade_version(&json!({"version":"v1.2.3"})).unwrap(),
            "v1.2.3"
        );
        assert!(upgrade_version(&json!({"version":""})).is_err());
        assert!(upgrade_version(&json!({"version":"a".repeat(66)})).is_err());
        assert!(upgrade_version(&json!({"version":123})).is_err());
    }
}
