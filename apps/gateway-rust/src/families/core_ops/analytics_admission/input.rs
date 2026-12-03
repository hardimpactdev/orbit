use std::{collections::BTreeSet, net::IpAddr, sync::LazyLock};

use laravel::axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
    route_engine::valid_domain,
};

static TIMEZONES: LazyLock<Option<BTreeSet<String>>> = LazyLock::new(|| {
    let table = std::fs::read_to_string("/usr/share/zoneinfo/zone.tab").ok()?;
    Some(
        table
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_whitespace().nth(2).map(str::to_owned))
            .chain(std::iter::once("UTC".to_owned()))
            .collect(),
    )
});

pub struct EnableInput {
    pub hosts: Vec<String>,
    pub timezone: String,
    pub goals: Vec<Value>,
}

pub fn enable(bytes: &[u8]) -> Result<EnableInput, Answer> {
    let body = strict_body(bytes, &["hosts", "timezone", "goals"], true)?;
    let mut errors = Map::new();
    let hosts = list(&body, "hosts", 10, &mut errors)
        .iter()
        .enumerate()
        .filter_map(|(i, host)| host_text(host, i, &mut errors))
        .collect::<Vec<_>>();
    let goals = list(&body, "goals", 100, &mut errors);
    for (index, goal) in goals.iter().enumerate() {
        validate_goal(goal, index, &mut errors);
    }
    let timezone = timezone(&body, &mut errors)?;
    if errors.is_empty() {
        let unique: BTreeSet<_> = hosts.iter().collect();
        if unique.len() != hosts.len() {
            add(&mut errors, "hosts", "Name each tracking host once.");
        }
    }
    if !errors.is_empty() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok(EnableInput {
        hosts,
        timezone,
        goals: goals.to_vec(),
    })
}

fn add(errors: &mut Map<String, Value>, key: &str, message: impl Into<String>) {
    if let Some(Value::Array(messages)) = errors.get_mut(key) {
        messages.push(json!(message.into()));
    } else {
        errors.insert(key.to_owned(), json!([message.into()]));
    }
}

fn list<'a>(
    body: &'a Map<String, Value>,
    field: &str,
    maximum: usize,
    errors: &mut Map<String, Value>,
) -> &'a [Value] {
    match body.get(field) {
        None => &[],
        Some(Value::Array(items)) if items.len() <= maximum => items,
        Some(Value::Array(_)) => {
            add(
                errors,
                field,
                format!("The {field} field must not have more than {maximum} items."),
            );
            &[]
        }
        Some(Value::Object(_)) => {
            add(errors, field, format!("The {field} field must be a list."));
            &[]
        }
        Some(_) => {
            add(
                errors,
                field,
                format!("The {field} field must be an array."),
            );
            &[]
        }
    }
}

fn host_text(host: &Value, index: usize, errors: &mut Map<String, Value>) -> Option<String> {
    let field = format!("hosts.{index}");
    let Some(text) = host.as_str() else {
        if host.is_null()
            || host.as_array().is_some_and(Vec::is_empty)
            || host.as_object().is_some_and(Map::is_empty)
        {
            add(errors, &field, format!("The {field} field is required."));
        } else {
            add(
                errors,
                &field,
                format!("The {field} field must be a string."),
            );
        }
        return None;
    };
    if text.trim().is_empty() {
        add(errors, &field, format!("The {field} field is required."));
        return None;
    }
    if text.chars().count() > 253 {
        add(
            errors,
            &field,
            format!("The {field} field must not be greater than 253 characters."),
        );
        return None;
    }
    let normalized = text
        .trim_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
        .to_lowercase();
    let reason = if normalized.parse::<IpAddr>().is_ok() {
        Some("A tracking host is a DNS name, not an IP address.")
    } else if !normalized.contains('.') || !valid_domain(&normalized) {
        Some(
            "A tracking host is a DNS host name such as analytics.example.com, without a scheme or a path.",
        )
    } else if normalized.ends_with(".orbit") {
        Some("A tracking host cannot use the reserved private orbit names.")
    } else {
        None
    };
    if let Some(reason) = reason {
        add(errors, &field, reason);
    }
    Some(normalized)
}

fn timezone(body: &Map<String, Value>, errors: &mut Map<String, Value>) -> Result<String, Answer> {
    let Some(value) = body.get("timezone") else {
        return Ok("Europe/Amsterdam".to_owned());
    };
    let allowed = TIMEZONES.as_ref().ok_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    })?;
    if !value.is_string() {
        add(errors, "timezone", "The timezone field must be a string.");
    }
    if value.as_str().is_none_or(|value| !allowed.contains(value)) {
        add(
            errors,
            "timezone",
            "The timezone field must be a valid timezone.",
        );
    }
    Ok(value.as_str().unwrap_or_default().to_owned())
}

fn validate_goal(goal: &Value, index: usize, errors: &mut Map<String, Value>) {
    let path = format!("goals.{index}");
    let Some(goal) = goal.as_object() else {
        add(errors, &path, format!("The {path} field must be an array."));
        return;
    };
    if goal
        .keys()
        .any(|key| !matches!(key.as_str(), "goal_type" | "goal"))
    {
        add(errors, &path, format!("The {path} field must be an array."));
    }
    let kind = goal.get("goal_type");
    let type_path = format!("{path}.goal_type");
    let required = match kind.and_then(Value::as_str) {
        Some("Goal.Pageview") => &["path"][..],
        Some("Goal.Revenue") => &["event_name", "currency"][..],
        Some("Goal.CustomEvent") => &["event_name"][..],
        _ => {
            if kind.is_none_or(Value::is_null) || kind.and_then(Value::as_str) == Some("") {
                add(
                    errors,
                    &type_path,
                    format!("The {type_path} field is required."),
                );
            } else {
                add(
                    errors,
                    &type_path,
                    format!("The selected {type_path} is invalid."),
                );
            }
            &[]
        }
    };
    let goal_path = format!("{path}.goal");
    let Some(fields) = goal.get("goal").and_then(Value::as_object) else {
        add(
            errors,
            &goal_path,
            format!("The {goal_path} field is required."),
        );
        return;
    };
    if fields.is_empty() {
        add(
            errors,
            &goal_path,
            format!("The {goal_path} field is required."),
        );
        return;
    }
    if fields.keys().any(|key| {
        !matches!(
            key.as_str(),
            "path" | "event_name" | "currency" | "custom_props"
        )
    }) {
        add(
            errors,
            &goal_path,
            format!("The {goal_path} field must be an array."),
        );
    }
    if !required.is_empty()
        && (required.iter().any(|key| !fields.contains_key(*key))
            || fields
                .keys()
                .any(|key| !required.contains(&key.as_str()) && key != "custom_props"))
    {
        add(
            errors,
            &goal_path,
            "Supply only the fields required by this goal type.",
        );
    }
    for (name, value) in fields {
        let field = format!("{goal_path}.{name}");
        match name.as_str() {
            "custom_props" => custom_props(value, &field, errors),
            "event_name" | "currency" | "path" => text_field(&field, name, value, errors),
            _ => {}
        }
    }
}

fn text_field(field: &str, name: &str, value: &Value, errors: &mut Map<String, Value>) {
    let Some(text) = value.as_str() else {
        add(
            errors,
            field,
            format!("The {field} field must be a string."),
        );
        return;
    };
    if name != "currency" && text.chars().count() > 2000 {
        add(
            errors,
            field,
            format!("The {field} field must not be greater than 2000 characters."),
        );
    }
    if name == "event_name" && text.is_empty() {
        add(
            errors,
            field,
            format!("The {field} field must be at least 1 characters."),
        );
    }
    if name == "path" && !text.starts_with('/') {
        add(
            errors,
            field,
            format!("The {field} field must start with one of the following: /."),
        );
    }
    if name == "currency"
        && (text.len() != 3 || !text.bytes().all(|byte| byte.is_ascii_uppercase()))
    {
        add(
            errors,
            field,
            format!("The {field} field format is invalid."),
        );
    }
    if text.contains(['\n', '\r', '\0']) {
        let goal = field.rsplit_once('.').map_or(field, |(parent, _)| parent);
        add(
            errors,
            goal,
            "Goal text must contain no control characters.",
        );
    }
}

fn custom_props(value: &Value, field: &str, errors: &mut Map<String, Value>) {
    let Some(props) = value.as_object() else {
        add(
            errors,
            field,
            "Goal properties must be an object with named keys.",
        );
        return;
    };
    if props.is_empty() || props.contains_key("") {
        add(
            errors,
            field,
            "Goal properties must be an object with named keys.",
        );
    }
    if props.len() > 3 {
        add(
            errors,
            field,
            format!("The {field} field must not have more than 3 items."),
        );
    }
    for (name, value) in props {
        let field = format!("{field}.{name}");
        if let Some(text) = value.as_str() {
            if text.is_empty() || text.contains(['\n', '\r', '\0']) {
                add(
                    errors,
                    &field,
                    format!("The {field} field format is invalid."),
                );
            }
            if text.chars().count() > 2000 {
                add(
                    errors,
                    &field,
                    format!("The {field} field must not be greater than 2000 characters."),
                );
            }
        } else {
            add(
                errors,
                &field,
                format!("The {field} field must be a string."),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enable_validates_tracking_hosts_and_goal_shapes() {
        let input = enable(br#"{"hosts":[" Stats.Example.com "],"timezone":"UTC","goals":[{"goal_type":"Goal.Revenue","goal":{"event_name":"Order","currency":"EUR"}}]}"#)
            .ok().unwrap();
        assert_eq!(input.hosts, ["stats.example.com"]);
        assert_eq!(input.timezone, "UTC");
        assert_eq!(input.goals.len(), 1);
        assert!(enable(br#"{"hosts":["docs.example.com","DOCS.EXAMPLE.COM"]}"#).is_err());
        assert!(enable(br#"{"hosts":["private.orbit"]}"#).is_err());
        assert!(
            enable(
                br#"{"goals":[{"goal_type":"Goal.Pageview","goal":{"event_name":"Wrong field"}}]}"#
            )
            .is_err()
        );
        assert_eq!(enable(b"[]").ok().unwrap().timezone, "Europe/Amsterdam");
    }
}
