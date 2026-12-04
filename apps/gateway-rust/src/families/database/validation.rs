//! The database FormRequests validate the original JSON. Laravel skips ordinary
//! rules for blank strings, then each form builds its typed payload from validated fields.

use std::borrow::Cow;

use bigdecimal::BigDecimal;
use laravel::db::AnyTransaction;
use serde_json::{Map, Value, json};

fn label(field: &str) -> Cow<'_, str> {
    if field.contains('.') {
        Cow::Borrowed(field)
    } else {
        field.replace('_', " ").into()
    }
}

pub(super) fn blank(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| super::sql_validation::trim(s).is_empty())
}

pub(super) fn add(errors: &mut Map<String, Value>, field: &str, message: String) {
    let messages = errors
        .entry(field)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .expect("field errors are message arrays");
    // Laravel's MessageBag keeps each distinct message once, in rule order.
    if !messages
        .iter()
        .any(|existing| existing.as_str() == Some(message.as_str()))
    {
        messages.push(json!(message));
    }
}

pub(super) fn required_value_missing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => super::sql_validation::trim(text).is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
        _ => false,
    }
}

pub(super) fn required(errors: &mut Map<String, Value>, field: &str, value: &Value) -> bool {
    if required_value_missing(value) {
        add(
            errors,
            field,
            format!("The {} field is required.", label(field)),
        );
        return false;
    }
    true
}

pub(super) fn missing(errors: &mut Map<String, Value>, field: &str) {
    add(
        errors,
        field,
        format!("The {} field must be missing.", label(field)),
    );
}

// Regex and size rules accept JSON numbers as PHP strings even after a string rule fails.
fn string_or_number(value: &Value) -> Option<Cow<'_, str>> {
    match value {
        Value::String(s) => Some(Cow::Borrowed(s)),
        Value::Number(n) if !n.is_i64() => {
            // PHP converts floating-point values to strings with 14 significant digits.
            let scientific = format!("{:.13e}", n.as_f64()?);
            let (mantissa, exponent) = scientific.split_once('e')?;
            let exponent: i32 = exponent.parse().ok()?;
            let result = if (-4..14).contains(&exponent) {
                scientific.parse::<f64>().ok()?.to_string()
            } else {
                let digits = mantissa.trim_end_matches('0');
                let mantissa = if digits.ends_with('.') {
                    format!("{digits}0")
                } else {
                    digits.to_owned()
                };
                format!("{mantissa}E{exponent:+}")
            };
            Some(Cow::Owned(result))
        }
        Value::Number(n) => Some(Cow::Owned(n.to_string())),
        _ => None,
    }
}

pub(super) fn size(value: &Value) -> usize {
    match value {
        Value::Array(values) => values.len(),
        Value::Object(values) => values.len(),
        Value::Bool(true) => 1,
        _ => string_or_number(value).map_or(0, |s| s.chars().count()),
    }
}

pub(super) fn string(
    errors: &mut Map<String, Value>,
    field: &str,
    value: &Value,
    min: usize,
    max: usize,
) {
    let label = label(field);
    if !value.is_string() {
        add(
            errors,
            field,
            format!("The {label} field must be a string."),
        );
    }
    let size = size(value);
    if size < min {
        add(
            errors,
            field,
            format!("The {label} field must be at least {min} characters."),
        );
    }
    if size > max {
        add(
            errors,
            field,
            format!("The {label} field must not be greater than {max} characters."),
        );
    }
}

pub(super) fn format(
    errors: &mut Map<String, Value>,
    field: &str,
    value: &Value,
    valid: impl FnOnce(&str) -> bool,
) {
    if !string_or_number(value).is_some_and(|s| valid(&s)) {
        add(
            errors,
            field,
            format!("The {} field format is invalid.", label(field)),
        );
    }
}

pub(super) fn slug(errors: &mut Map<String, Value>, field: &str, value: &Value) {
    if required(errors, field, value) {
        string(errors, field, value, 0, 63);
        format(errors, field, value, super::create::slug_format);
    }
}

// Laravel applies FILTER_VALIDATE_INT before the form's strict JSON integer rule.
fn laravel_integer(value: &Value) -> Option<i64> {
    if value == true {
        return Some(1);
    }
    let text = string_or_number(value)?;
    let text = text.trim_matches([' ', '\t', '\n', '\r', '\x0b']);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

// Numeric rules compare decimal values exactly. For nonnumeric inputs Laravel
// uses the string length or collection size. Exponents outside ±1000 fail both bounds.
fn numeric_size(value: &Value) -> Option<BigDecimal> {
    if let Some(text) = string_or_number(value) {
        let text = text.trim_matches([' ', '\t', '\n', '\r']);
        if text.bytes().any(|b| b.is_ascii_digit()) && text.parse::<f64>().is_ok() {
            if let Some((_, exponent)) = text.split_once(['e', 'E'])
                && !exponent
                    .parse::<i64>()
                    .is_ok_and(|e| (-1000..=1000).contains(&e))
            {
                return None;
            }
            return text.parse().ok();
        }
    }
    Some(BigDecimal::from(size(value) as u64))
}

// Laravel checks exists only after the integer and minimum rules pass.
pub(super) async fn reference_exists(
    tx: &mut AnyTransaction<'_>,
    fields: &Map<String, Value>,
    field: &str,
) -> laravel::Result<bool> {
    let Some(id) = fields
        .get(field)
        .and_then(laravel_integer)
        .filter(|n| *n > 0)
    else {
        return Ok(true);
    };
    let sql = match field {
        "node_id" => "select id from nodes where id=?",
        "instance_id" => "select id from instances where id=?",
        _ => unreachable!("database form reference"),
    };
    Ok(tx.query(sql).bind(id).scalar::<i64>().await?.is_some())
}

pub(super) fn integer(errors: &mut Map<String, Value>, field: &str, value: &Value, exists: bool) {
    let (min, max) = match field {
        "node_id" | "instance_id" => (1, None),
        "port" => (1, Some(65535)),
        "test_processes" => (1, Some(32)),
        "database" => (0, Some(999)),
        _ => unreachable!("declared database integer field"),
    };
    let label = label(field);
    if laravel_integer(value).is_none() {
        add(
            errors,
            field,
            format!("The {label} field must be an integer."),
        );
    }
    let size = numeric_size(value);
    if size.as_ref().is_none_or(|n| n < &BigDecimal::from(min)) {
        add(
            errors,
            field,
            format!("The {label} field must be at least {min}."),
        );
    }
    if let Some(max) = max
        && size.as_ref().is_none_or(|n| n > &BigDecimal::from(max))
    {
        add(
            errors,
            field,
            format!("The {label} field must not be greater than {max}."),
        );
    }
    if !exists {
        add(errors, field, format!("The selected {label} is invalid."));
    }
    // The strictInteger callback uses the raw attribute name.
    if value.as_i64().is_none() && !value.is_null() {
        add(
            errors,
            field,
            format!("The {field} field must be an integer."),
        );
    }
}
