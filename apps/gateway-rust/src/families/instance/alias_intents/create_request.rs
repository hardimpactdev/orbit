use serde_json::{Map, Value, json};

use crate::{
    activity_http::{Answer, error},
    public_http::strict_body,
};

use super::branch::Selection;

/// Validate the raw Conn clone request after Project authorization.
#[allow(dead_code, reason = "Conn create admission consumes this request")]
pub(crate) fn parse(
    bytes: &[u8],
    default_branch: &str,
) -> Result<(String, Option<Selection>), Answer> {
    let fields = strict_body(bytes, &["name", "branch"], false)?;
    let mut errors = Map::new();
    let mut add = |field: &str, message: &str| {
        errors
            .entry(field)
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .expect("validation messages are arrays")
            .push(json!(message));
    };

    let name = fields.get("name");
    match name {
        Some(Value::String(name)) if !name.trim().is_empty() => {
            if name.chars().count() > 63 {
                add(
                    "name",
                    "The name field must not be greater than 63 characters.",
                );
            }
            if !valid_instance_name(name) {
                add("name", "The name field format is invalid.");
            }
        }
        value if required_empty(value) => add("name", "The name field is required."),
        value => {
            add("name", "The name field must be a string.");
            if !value
                .is_some_and(|value| value.is_number() && valid_instance_name(&value.to_string()))
            {
                add("name", "The name field format is invalid.");
            }
        }
    }

    let mut selection = None;
    if let Some(branch) = fields.get("branch") {
        if required_empty(Some(branch)) {
            add("branch", "The branch field is required.");
        } else if branch.as_object().is_none_or(|object| {
            object
                .keys()
                .any(|key| !["mode", "from", "name"].contains(&key.as_str()))
        }) {
            add("branch", "The branch field must be an array.");
        }
        let mode = branch.get("mode");
        match mode.and_then(Value::as_str) {
            Some(mode @ ("new" | "existing")) => {
                let (required, forbidden) = if mode == "new" {
                    ("from", "name")
                } else {
                    ("name", "from")
                };
                let source = branch[required]
                    .as_str()
                    .filter(|value| valid_branch(value));
                if source.is_none() {
                    add(
                        &format!("branch.{required}"),
                        "A short Git branch name without refs/ is required.",
                    );
                }
                if branch.get(forbidden).is_some() {
                    add(
                        &format!("branch.{forbidden}"),
                        "This field is not allowed in this mode.",
                    );
                }
                if mode == "new"
                    && name
                        .and_then(Value::as_str)
                        .is_some_and(|value| !valid_branch(value))
                {
                    add("name", "The derived Git branch name is invalid.");
                }
                if let Some(source) = source {
                    selection = Some(Selection {
                        mode: mode.to_owned(),
                        target: if mode == "new" {
                            name.and_then(Value::as_str).unwrap_or_default()
                        } else {
                            source
                        }
                        .to_owned(),
                        base: (mode == "new").then(|| source.to_owned()),
                        source_sha: None,
                    });
                }
            }
            _ if required_empty(mode) => {
                if !required_empty(Some(branch)) {
                    add(
                        "branch.mode",
                        "The branch.mode field is required when branch is present.",
                    );
                }
            }
            Some(_) => add("branch.mode", "The selected branch.mode is invalid."),
            None => {
                add("branch.mode", "The branch.mode field must be a string.");
                add("branch.mode", "The selected branch.mode is invalid.");
            }
        }
    }

    if name
        .and_then(Value::as_str)
        .is_some_and(|name| name == "default" || name == default_branch)
    {
        add(
            "name",
            "A thread starts in a new clone; this name means the default Instance.",
        );
    }
    if !errors.is_empty() {
        return Err(error(
            laravel::axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok((
        name.and_then(Value::as_str).unwrap_or_default().to_owned(),
        selection,
    ))
}

fn required_empty(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(value)) => value.trim().is_empty(),
        Some(Value::Object(value)) => value.is_empty(),
        Some(Value::Array(value)) => value.is_empty(),
        _ => false,
    }
}

fn valid_instance_name(value: &str) -> bool {
    let alphanumeric = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    value.as_bytes().first().is_some_and(alphanumeric)
        && value.as_bytes().last().is_some_and(alphanumeric)
        && value
            .as_bytes()
            .iter()
            .all(|byte| alphanumeric(byte) || *byte == b'-')
}

fn valid_branch(value: &str) -> bool {
    (1..=255).contains(&value.len())
        && value != "HEAD"
        && !value.starts_with('-')
        && !value.starts_with("refs/")
        && !value.ends_with('.')
        && !value.contains("..")
        && !value.contains("@{")
        && !value
            .bytes()
            .any(|byte| byte <= b' ' || byte == 127 || b"~^:?*[\\".contains(&byte))
        && value.split('/').all(|segment| {
            !segment.is_empty() && !segment.starts_with('.') && !segment.ends_with(".lock")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_branches_preserve_the_source_until_reservation() {
        let (name, selection) = parse(
            br#"{"name":"work","branch":{"mode":"new","from":"main"}}"#,
            "main",
        )
        .unwrap();
        assert_eq!(name, "work");
        let selection = selection.unwrap();
        assert_eq!(selection.target, "work");
        assert_eq!(selection.base.as_deref(), Some("main"));
        assert_eq!(selection.source_sha, None);
    }

    #[test]
    fn refuses_default_alias_and_full_refs() {
        let answer = parse(br#"{"name":"main","branch":{"mode":"existing","name":"refs/heads/topic","from":null}}"#, "main").unwrap_err();
        for field in ["name", "branch.name", "branch.from"] {
            assert!(answer.1["error"]["details"][field].is_array(), "{field}");
        }
    }
}
