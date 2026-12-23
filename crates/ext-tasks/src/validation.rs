use orbit_extension::Refusal;
use serde_json::{Map, Value};

use crate::trim_text;

/// Lower-case letters and digits in words joined by single dashes.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Not absolute and no `..` segment.
pub(crate) fn safe_path(path: &str) -> bool {
    !path.starts_with('/') && !path.split('/').any(|segment| segment == "..")
}

/// Field errors gathered across a request, refused together as 422 `validation_failed` with each field's messages in
/// `details`.
#[derive(Debug, Default)]
pub(crate) struct Errors(pub(crate) Vec<(String, String)>);

impl Errors {
    pub(crate) fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.0.push((field.into(), message.into()));
    }

    /// A required string member of `map` at `at`: present, a string, not blank and at most `max` characters.
    pub(crate) fn required_text(
        &mut self,
        map: &Map<String, Value>,
        at: &str,
        key: &str,
        max: usize,
    ) -> Option<String> {
        let text = match map.get(key) {
            None | Some(Value::Null) => None,
            Some(v) => Some(self.text(at, key, v, max)?),
        };
        if let Some(text) = text.filter(|text| !trim_text(text).is_empty()) {
            return Some(text);
        }
        self.add(field_name(at, key), "is required");
        None
    }

    /// A string of at most `max` characters.
    pub(crate) fn text(&mut self, at: &str, key: &str, v: &Value, max: usize) -> Option<String> {
        let field = field_name(at, key);
        match v.as_str() {
            None => {
                self.add(field, "must be a string");
                None
            }
            Some(s) if s.chars().count() > max => {
                self.add(field, format!("must be at most {max} characters"));
                None
            }
            Some(s) => Some(s.to_owned()),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn refusal(self) -> Refusal {
        let mut message = String::new();
        let mut fields: Map<String, Value> = Map::new();
        for (i, (field, m)) in self.0.iter().enumerate() {
            if i > 0 {
                message.push_str("; ");
            }
            message.push_str(field);
            message.push_str(": ");
            message.push_str(m);
            match fields
                .entry(field.clone())
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                Value::Array(list) => list.push(Value::String(m.clone())),
                _ => unreachable!("every entry is a list"),
            }
        }
        crate::validation(message).with_details(serde_json::json!({ "fields": fields }))
    }

    pub(crate) fn finish(self) -> Result<(), Refusal> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self.refusal())
        }
    }
}

fn field_name(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    }
}
