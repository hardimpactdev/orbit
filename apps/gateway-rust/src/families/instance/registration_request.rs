//! Public registration fields and pre-transaction Route material.

use laravel::axum::http::StatusCode;
use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission,
    public_http::strict_body,
    route_publication::contributions::Contributions,
};

#[allow(
    dead_code,
    reason = "The public registration handler consumes this request"
)]
pub(super) struct RegistrationRequest {
    pub(super) source_path: String,
    pub(super) project: Option<i64>,
    pub(super) name: Option<String>,
    pub(super) root: Option<String>,
    pub(super) domain: Option<String>,
    pub(super) setup: bool,
}

impl RegistrationRequest {
    #[allow(
        dead_code,
        reason = "Registration validation runs before admission or a keyed replay"
    )]
    pub(super) async fn validate(raw: &[u8]) -> laravel::Result<Result<Self, Answer>> {
        let fields = match strict_body(
            raw,
            &[
                "source_path",
                "project_id",
                "instance_name",
                "root",
                "domain",
                "setup",
            ],
            false,
        ) {
            Ok(fields) => fields,
            Err(answer) => return Ok(Err(answer)),
        };
        let project_id = fields.get("project_id").and_then(integer_rule);
        let project_type = if let Some(id) = project_id {
            gateway_db()?
                .query("select type from projects where id=?")
                .bind(id)
                .scalar::<String>()
                .await?
        } else {
            None
        };
        Ok(Self::from_fields(
            fields,
            project_id,
            project_type.as_deref(),
        ))
    }

    fn from_fields(
        fields: Map<String, Value>,
        project_id: Option<i64>,
        project_type: Option<&str>,
    ) -> Result<Self, Answer> {
        let mut errors = Map::new();
        for (field, label, max) in [
            ("source_path", "source path", 4096),
            ("instance_name", "instance name", 63),
            ("root", "root", 255),
            ("domain", "domain", 253),
        ] {
            let Some(value) = fields.get(field) else {
                if field == "source_path" {
                    errors.insert(field.into(), json!(["The source path field is required."]));
                }
                continue;
            };
            if field == "source_path"
                && (value.is_null()
                    || value.as_str().is_some_and(|path| path.trim().is_empty())
                    || value.as_array().is_some_and(Vec::is_empty)
                    || value.as_object().is_some_and(Map::is_empty))
            {
                errors.insert(field.into(), json!(["The source path field is required."]));
                continue;
            }
            let Some(value) = value.as_str() else {
                errors.insert(
                    field.into(),
                    json!([format!("The {label} field must be a string.")]),
                );
                continue;
            };
            let mut messages = Vec::new();
            if value.chars().count() > max {
                messages.push(format!(
                    "The {label} field must not be greater than {max} characters."
                ));
            }
            match field {
                "source_path" if !value.starts_with('/') || value.bytes().any(|byte| byte < 32) => {
                    messages.push("The source path field format is invalid.".into());
                }
                "root" if !valid_root(value, project_type.unwrap_or("laravel-package")) => {
                    messages.push("The root must be a normalized relative Project path.".into());
                }
                "domain" if !crate::route_engine::valid_domain(&normalize_domain(value)) => {
                    messages.push("The Route domain is invalid.".into());
                }
                _ => {}
            }
            if !messages.is_empty() {
                errors.insert(field.into(), json!(messages));
            }
        }
        if fields.contains_key("project_id") {
            if project_id.is_none() {
                errors.insert(
                    "project_id".into(),
                    json!(["The project id field must be an integer."]),
                );
            } else if project_type.is_none() {
                errors.insert(
                    "project_id".into(),
                    json!(["The selected project id is invalid."]),
                );
            }
        }
        if fields.get("setup").is_some_and(|value| {
            !value.is_boolean()
                && !matches!(value.as_i64(), Some(0 | 1))
                && !matches!(value.as_str(), Some("0" | "1"))
        }) {
            errors.insert(
                "setup".into(),
                json!(["The setup field must be true or false."]),
            );
        }
        if !errors.is_empty() {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                Value::Object(errors),
            ));
        }

        let string = |field: &str| fields.get(field).and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            source_path: string("source_path").unwrap_or_default(),
            project: fields.get("project_id").and_then(Value::as_i64),
            name: string("instance_name"),
            root: string("root"),
            domain: string("domain"),
            setup: fields.get("setup").and_then(Value::as_bool) == Some(true),
        })
    }

    /// Call after caller and Node authorization, before taking the registration writer.
    #[allow(
        dead_code,
        reason = "Registration uses the qualified contributions with the writer snapshot"
    )]
    pub(super) async fn fetch_contributions(
        &self,
        request_id: &str,
        caller: i64,
    ) -> laravel::Result<Option<Contributions>> {
        if self.domain.is_none() {
            return Ok(None);
        }
        credential_admission::caddy_contributions(request_id, caller, caller)
            .await
            .map(Some)
    }
}

fn normalize_domain(domain: &str) -> String {
    domain
        .trim_matches([' ', '\n', '\r', '\t', '\0', '\u{b}'])
        .to_lowercase()
}

pub(super) fn valid_root(root: &str, project_type: &str) -> bool {
    if root == "." {
        return matches!(project_type, "laravel-package" | "node-package");
    }
    root.len() <= 255
        && root.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn integer_rule(value: &Value) -> Option<i64> {
    if value.is_boolean() {
        return value.as_bool().filter(|value| *value).map(|_| 1);
    }
    if let Some(integer) = value.as_i64() {
        return Some(integer);
    }
    if let Some(float) = value.as_f64() {
        return (float.fract() == 0.0 && float >= i64::MIN as f64 && float < i64::MAX as f64)
            .then_some(float as i64);
    }
    let raw = value
        .as_str()?
        .trim_matches([' ', '\t', '\n', '\r', '\u{b}']);
    let digits = raw.trim_start_matches(['+', '-']);
    (!digits.is_empty()
        && digits.bytes().all(|byte| byte.is_ascii_digit())
        && (digits.len() == 1 || !digits.starts_with('0')))
    .then(|| raw.parse().ok())
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supports_absent_optional_fields() {
        let request = RegistrationRequest::from_fields(
            json!({"source_path": "/checkout"})
                .as_object()
                .unwrap()
                .clone(),
            None,
            None,
        )
        .ok()
        .unwrap();
        assert_eq!(request.source_path, "/checkout");
        assert!(request.domain.is_none());
        assert!(request.name.is_none());
        assert!(request.root.is_none());
        assert!(request.project.is_none());
        assert!(!request.setup);
    }

    #[test]
    fn keeps_php_payload_types_after_laravel_validation() {
        let input = RegistrationRequest::from_fields(
            json!({"source_path":"/checkout","project_id":"7","setup":1})
                .as_object()
                .unwrap()
                .clone(),
            Some(7),
            Some("laravel-app"),
        )
        .ok()
        .unwrap();
        assert_eq!(input.source_path, "/checkout");
        assert_eq!(input.project, None);
        assert!(!input.setup);

        let input = RegistrationRequest::from_fields(
            json!({"source_path":"/checkout","project_id":7,"setup":true,"domain":"App.Example"})
                .as_object()
                .unwrap()
                .clone(),
            Some(7),
            Some("laravel-app"),
        )
        .ok()
        .unwrap();
        assert_eq!(input.project, Some(7));
        assert!(input.setup);
        assert_eq!(input.domain.as_deref(), Some("App.Example"));
    }

    #[test]
    fn reports_stock_path_domain_and_setup_errors_together() {
        let (status, body, _) = RegistrationRequest::from_fields(
            json!({"source_path":"relative","project_id":7,"setup":"true","root":".","domain":"-invalid"})
                .as_object().unwrap().clone(),
            Some(7),
            Some("laravel-app"),
        ).err().unwrap();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let details = &body["error"]["details"];
        assert_eq!(
            details["source_path"][0],
            "The source path field format is invalid."
        );
        assert_eq!(
            details["setup"][0],
            "The setup field must be true or false."
        );
        assert_eq!(
            details["root"][0],
            "The root must be a normalized relative Project path."
        );
        assert_eq!(details["domain"][0], "The Route domain is invalid.");
    }
}
