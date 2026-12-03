//! Public Route mutation input before publication planning.

use laravel::axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
    route_engine::valid_domain,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Publication {
    Private,
    Public,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Update {
    pub domain: Option<String>,
    pub publication: Option<Publication>,
    /// Outer None leaves the web root alone. Inner None clears it.
    pub web_root: Option<Option<String>>,
}

const WEB_ROOT_ERROR: &str = "The web root must be a normalized relative path inside the checkout, such as apps/docs/public. It cannot be ., absolute, or contain ...";

pub fn update(bytes: &[u8]) -> Result<Update, Answer> {
    let fields = strict_body(bytes, &["domain", "publication", "web_root"], false)?;
    let mut errors = Map::new();
    if fields.is_empty() {
        add(&mut errors, "body", "Provide at least one Route update.");
    }
    let domain = fields.get("domain").and_then(|value| {
        if let Some(domain) = value.as_str() {
            let normalized = domain.trim().to_lowercase();
            if normalized.is_empty() {
                add(&mut errors, "domain", "The domain field is required.");
            } else if domain.chars().count() > 253 {
                add(
                    &mut errors,
                    "domain",
                    "The domain field must not be greater than 253 characters.",
                );
            }
            if !valid_domain(&normalized) {
                add(&mut errors, "domain", "The Route domain is invalid.");
            }
            Some(normalized)
        } else {
            add(
                &mut errors,
                "domain",
                if value.is_null() {
                    "The domain field is required."
                } else {
                    "The domain field must be a string."
                },
            );
            None
        }
    });
    let publication = fields
        .get("publication")
        .and_then(|value| match value.as_str() {
            Some("private") => Some(Publication::Private),
            Some("public") => Some(Publication::Public),
            other => {
                add(
                    &mut errors,
                    "publication",
                    if value.is_null() || other.is_some_and(|s| s.trim().is_empty()) {
                        "The publication field is required."
                    } else {
                        "The selected publication is invalid."
                    },
                );
                None
            }
        });
    let web_root = fields.get("web_root").map(|value| match value {
        Value::Null => None,
        Value::String(root) => {
            if root.chars().count() > 255 {
                add(
                    &mut errors,
                    "web_root",
                    "The web root field must not be greater than 255 characters.",
                );
            }
            if !valid_root(root.trim()) {
                add(&mut errors, "web_root", WEB_ROOT_ERROR);
            }
            Some(root.clone())
        }
        _ => {
            add(
                &mut errors,
                "web_root",
                "The web root field must be a string.",
            );
            None
        }
    });
    if errors.is_empty() {
        Ok(Update {
            domain,
            publication,
            web_root,
        })
    } else {
        Err(validation(Value::Object(errors)))
    }
}

pub fn offline(bytes: &[u8]) -> Result<bool, Answer> {
    let fields = strict_body(bytes, &["offline", "route"], true)?;
    match fields.get("offline") {
        None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(validation(
            json!({"offline": ["The offline field must be true or false."]}),
        )),
    }
}

fn valid_root(root: &str) -> bool {
    root.len() <= 255
        && root.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn add(errors: &mut Map<String, Value>, field: &str, message: &str) {
    if let Some(messages) = errors
        .entry(field)
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        messages.push(json!(message));
    }
}

fn validation(details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        details,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_unchanged_web_root_from_explicit_clear() {
        assert_eq!(
            update(br#"{"domain":" NEW.example "}"#).unwrap(),
            Update {
                domain: Some("new.example".into()),
                publication: None,
                web_root: None,
            }
        );
        assert_eq!(
            update(br#"{"web_root":null}"#).unwrap().web_root,
            Some(None)
        );
        assert_eq!(
            update(br#"{"web_root":"docs/public"}"#).unwrap().web_root,
            Some(Some("docs/public".into()))
        );
        assert_eq!(
            update(br#"{"web_root":"../public"}"#).unwrap_err().1["error"]["details"]["web_root"]
                [0],
            WEB_ROOT_ERROR
        );
        assert!(update(b"{}").is_err());
    }

    #[test]
    fn accepts_the_legacy_empty_array_and_rejects_non_boolean_offline() {
        assert!(!offline(b"[]").unwrap());
        assert!(offline(br#"{"offline":true,"route":4}"#).unwrap());
        assert!(offline(br#"{"offline":"true"}"#).is_err());
    }
}
