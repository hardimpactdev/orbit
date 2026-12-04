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

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct EnableInput {
    pub hosts: Vec<String>,
    pub timezone: String,
    pub goals: Vec<Value>,
}

pub fn enable(bytes: &[u8], parsed_goals: Option<&Value>) -> Result<EnableInput, Answer> {
    let body = strict_body(bytes, &["hosts", "timezone", "goals"], true)?;
    let mut errors = Map::new();
    let mut hosts: Vec<_> = list(&body, "hosts", 10, &mut errors)
        .iter()
        .enumerate()
        .filter_map(|(i, host)| host_text(host, i, &mut errors))
        .collect();
    let mut goals = list(&body, "goals", 100, &mut errors).to_vec();
    for (index, goal) in goals.iter_mut().enumerate() {
        validate_goal(goal, index, &mut errors);
    }
    let timezone = timezone(&body, &mut errors)?;
    if errors.is_empty() {
        // FormRequest validates the exact JSON body. Its goals accessor uses Laravel's parsed input.
        if let Some(parsed) = parsed_goals {
            goals = match parsed {
                Value::Array(values) => values.clone(),
                Value::Object(values) => values.values().cloned().collect(),
                _ => Vec::new(),
            };
        }
        for (index, goal) in goals.iter_mut().enumerate() {
            check_goal(goal, index, &mut errors);
        }
        for (index, host) in hosts.iter_mut().enumerate() {
            *host = trim_php(host).to_lowercase();
            if let Some(reason) = host_refusal(host) {
                add(&mut errors, &format!("hosts.{index}"), reason);
            }
        }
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
        goals,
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
    if trim_php(text).is_empty() {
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
    Some(text.to_owned())
}

fn trim_php(text: &str) -> &str {
    text.trim_matches([' ', '\t', '\n', '\r', '\0', '\u{b}'])
}

fn host_refusal(host: &str) -> Option<&'static str> {
    if host.parse::<IpAddr>().is_ok() {
        Some("A tracking host is a DNS name, not an IP address.")
    } else if !host.contains('.') || !valid_domain(host) {
        Some(
            "A tracking host is a DNS host name such as analytics.example.com, without a scheme or a path.",
        )
    } else if host.ends_with(".orbit") {
        Some("A tracking host cannot use the reserved private orbit names.")
    } else {
        None
    }
}

fn timezone(body: &Map<String, Value>, errors: &mut Map<String, Value>) -> Result<String, Answer> {
    let Some(value) = body.get("timezone") else {
        return Ok("Europe/Amsterdam".to_owned());
    };
    if let Some(text) = value.as_str().filter(|text| trim_php(text).is_empty()) {
        return Ok(text.to_owned());
    }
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
    let object = goal.as_object();
    let goal_array = object.is_some() || goal.as_array().is_some_and(Vec::is_empty);
    if (!goal_array && !goal.as_str().is_some_and(|text| trim_php(text).is_empty()))
        || object.is_some_and(|goal| {
            goal.keys()
                .any(|key| !matches!(key.as_str(), "goal_type" | "goal"))
        })
    {
        add(errors, &path, format!("The {path} field must be an array."));
    }

    let kind = &goal["goal_type"];
    let type_path = format!("{path}.goal_type");
    if required_missing(kind) {
        add(
            errors,
            &type_path,
            format!("The {type_path} field is required."),
        );
    } else if !matches!(
        kind.as_str(),
        Some("Goal.Pageview" | "Goal.Revenue" | "Goal.CustomEvent")
    ) {
        add(
            errors,
            &type_path,
            format!("The selected {type_path} is invalid."),
        );
    }

    let fields = &goal["goal"];
    let goal_path = format!("{path}.goal");
    if required_missing(fields) {
        add(
            errors,
            &goal_path,
            format!("The {goal_path} field is required."),
        );
        return;
    }
    if fields.as_object().is_none_or(|fields| {
        fields.keys().any(|key| {
            !matches!(
                key.as_str(),
                "path" | "event_name" | "currency" | "custom_props"
            )
        })
    }) {
        add(
            errors,
            &goal_path,
            format!("The {goal_path} field must be an array."),
        );
    }
    for name in ["event_name", "path", "currency"] {
        if let Some(value) = fields.get(name) {
            text_field(&format!("{goal_path}.{name}"), name, value, errors);
        }
    }
    if let Some(props) = fields.get("custom_props") {
        custom_props(props, &format!("{goal_path}.custom_props"), errors);
    }
}

fn required_missing(value: &Value) -> bool {
    value.is_null()
        || value.as_str().is_some_and(|text| trim_php(text).is_empty())
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(Map::is_empty)
}

fn check_goal(goal: &mut Value, index: usize, errors: &mut Map<String, Value>) {
    let required = match goal["goal_type"].as_str() {
        Some("Goal.Pageview") => &["path"][..],
        Some("Goal.Revenue") => &["event_name", "currency"][..],
        _ => &["event_name"][..],
    };
    let Some(fields) = goal["goal"].as_object_mut() else {
        return;
    };
    let field = format!("goals.{index}.goal");
    if required.iter().any(|key| !fields.contains_key(*key))
        || fields
            .keys()
            .any(|key| !required.contains(&key.as_str()) && key != "custom_props")
    {
        add(
            errors,
            &field,
            "Supply only the fields required by this goal type.",
        );
    }
    if let Some(props) = fields.get("custom_props") {
        if props.as_array().is_some_and(Vec::is_empty)
            || props.as_object().is_some_and(Map::is_empty)
        {
            fields.remove("custom_props");
        } else if props.is_array()
            || props
                .as_object()
                .is_some_and(|props| props.contains_key(""))
        {
            add(
                errors,
                &format!("{field}.custom_props"),
                "Goal properties must be an object with named keys.",
            );
        }
    }
    for value in fields.values() {
        if value
            .as_str()
            .is_some_and(|text| text.contains(['\n', '\r', '\0']))
        {
            add(
                errors,
                &field,
                "Goal text must contain no control characters.",
            );
        }
    }
}

fn text_field(field: &str, name: &str, value: &Value, errors: &mut Map<String, Value>) {
    let text = value.as_str();
    if text.is_some_and(|text| trim_php(text).is_empty()) {
        return;
    }
    if text.is_none() {
        add(
            errors,
            field,
            format!("The {field} field must be a string."),
        );
    }
    if name == "path" && text.is_none_or(|text| !text.starts_with('/')) {
        add(
            errors,
            field,
            format!("The {field} field must start with one of the following: /."),
        );
    }
    if name != "currency" && text.is_some_and(|text| text.chars().count() > 2000) {
        add(
            errors,
            field,
            format!("The {field} field must not be greater than 2000 characters."),
        );
    }
    if name == "currency"
        && text.is_none_or(|text| {
            text.len() != 3 || !text.bytes().all(|byte| byte.is_ascii_uppercase())
        })
    {
        add(
            errors,
            field,
            format!("The {field} field format is invalid."),
        );
    }
}

fn custom_props(value: &Value, field: &str, errors: &mut Map<String, Value>) {
    if value.as_str().is_some_and(|text| trim_php(text).is_empty()) {
        return;
    }
    let props: Vec<_> = match value {
        Value::Object(props) => props
            .iter()
            .map(|(name, value)| (name.clone(), value))
            .collect(),
        Value::Array(props) => props
            .iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), value))
            .collect(),
        _ => {
            add(
                errors,
                field,
                format!("The {field} field must be an array."),
            );
            return;
        }
    };
    if props.len() > 3 {
        add(
            errors,
            field,
            format!("The {field} field must not have more than 3 items."),
        );
    }
    for (name, value) in props {
        let field = format!("{field}.{name}");
        let text = value.as_str();
        if text.is_some_and(|text| trim_php(text).is_empty()) {
            continue;
        }
        if text.is_none() {
            add(
                errors,
                &field,
                format!("The {field} field must be a string."),
            );
        }
        if value.is_null()
            || value.as_array().is_some_and(Vec::is_empty)
            || value.as_object().is_some_and(Map::is_empty)
        {
            add(
                errors,
                &field,
                format!("The {field} field must be at least 1 characters."),
            );
        }
        if text.is_some_and(|text| text.chars().count() > 2000) {
            add(
                errors,
                &field,
                format!("The {field} field must not be greater than 2000 characters."),
            );
        }
        if text.is_none_or(|text| text.contains(['\n', '\r', '\0'])) {
            add(
                errors,
                &field,
                format!("The {field} field format is invalid."),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enable(bytes: &[u8]) -> Result<EnableInput, Answer> {
        super::enable(bytes, None)
    }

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
    #[test]
    fn enable_matches_php_rule_then_callback_order() {
        let errors = |body: &[u8]| enable(body).err().unwrap().1["error"]["details"].clone();
        assert_eq!(
            errors(br#"{"hosts":["invalid.orbit","INVALID.ORBIT"]}"#),
            json!({
                "hosts.0":["A tracking host cannot use the reserved private orbit names."],
                "hosts.1":["A tracking host cannot use the reserved private orbit names."],
                "hosts":["Name each tracking host once."],
            }),
        );
        assert_eq!(
            errors(br#"{"hosts":["invalid.orbit"],"timezone":"Bad"}"#),
            json!({"timezone":["The timezone field must be a valid timezone."]}),
        );
        let input = enable(br#"{"timezone":"","goals":[{"goal_type":"Goal.CustomEvent","goal":{"event_name":" ","custom_props":[]}}]}"#)
            .ok().unwrap();
        assert_eq!(input.timezone, "");
        assert_eq!(
            input.goals,
            [json!({"goal_type":"Goal.CustomEvent","goal":{"event_name":" "}})]
        );
    }
}
