//! Typed deliverables: what a task, or one subtask, must deliver. The API checks each list before it is stored.
//!
//! - `file`: a path or glob the diff creates or modifies (`path`, `change`: `created`, `modified` or `any`).
//! - `command`: a command the check runs that exits with 0 (`command`, `directory`, default `.`). `fails_on_base`
//!   asks that it also fails on the start commit with only `paths` (test files) laid over it.
//! - `review`: an item the reviewer confirms.

use std::collections::BTreeMap;

use orbit_extension::Refusal;
use serde::Serialize;
use serde_json::{Map, Value};

/// How a deliverable is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Command,
    Review,
}

/// One checked deliverable, as stored and shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum Deliverable {
    File {
        id: String,
        description: String,
        path: String,
        change: String,
    },
    Command {
        id: String,
        description: String,
        command: String,
        directory: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        fails_on_base: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        paths: Option<Vec<String>>,
    },
    Review {
        id: String,
        description: String,
    },
}

const FIELDS: [&str; 9] = [
    "id",
    "type",
    "description",
    "path",
    "change",
    "command",
    "directory",
    "fails_on_base",
    "paths",
];

/// The most deliverables one list holds is not capped by Orbit; each command's `paths` holds at most 100.
const MAX_PATHS: usize = 100;

impl Deliverable {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::File { .. } => Kind::File,
            Self::Command { .. } => Kind::Command,
            Self::Review { .. } => Kind::Review,
        }
    }

    fn id(&self) -> &str {
        match self {
            Self::File { id, .. } | Self::Command { id, .. } | Self::Review { id, .. } => id,
        }
    }

    /// Checks a request's deliverable list. Every problem is reported at once, each under its field, such as
    /// `deliverables.0.path`.
    pub(crate) fn parse_list(value: &Value) -> Result<Vec<Self>, Refusal> {
        Self::parse_at("deliverables", value)
    }

    /// [`Deliverable::parse_list`] for the list at `field`, such as `subtasks.1.deliverables`.
    pub(crate) fn parse_at(field: &str, value: &Value) -> Result<Vec<Self>, Refusal> {
        let mut errors = Errors::default();
        let Some(items) = value.as_array() else {
            errors.add(field, "must be a list");
            return Err(errors.refusal());
        };
        let mut parsed = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            if let Some(d) = parse_one(&mut errors, &format!("{field}.{i}"), item) {
                parsed.push(d);
            }
        }
        let mut seen = BTreeMap::new();
        for d in &parsed {
            *seen.entry(d.id()).or_insert(0) += 1;
        }
        let repeated: Vec<_> = seen
            .iter()
            .filter(|(_, n)| **n > 1)
            .map(|(id, _)| *id)
            .collect();
        if !repeated.is_empty() {
            errors.add(
                field,
                format!(
                    "Each deliverable id must be unique within its list. Repeated: {}.",
                    repeated.join(", ")
                ),
            );
        }
        errors.finish()?;
        Ok(parsed)
    }

    /// The stored JSON list, as [`Deliverable::parse_list`] wrote it.
    pub(crate) fn from_stored(text: &str) -> laravel::Result<Vec<Self>> {
        let value: Value = serde_json::from_str(text)
            .map_err(|e| laravel::Error::msg(format!("stored deliverables: {e}")))?;
        Self::parse_list(&value)
            .map_err(|r| laravel::Error::msg(format!("stored deliverables: {}", r.message)))
    }
}

fn parse_one(errors: &mut Errors, at: &str, item: &Value) -> Option<Deliverable> {
    let Some(map) = item.as_object() else {
        errors.add(at, "must be an object");
        return None;
    };
    for key in map.keys() {
        if !FIELDS.contains(&key.as_str()) {
            errors.add(format!("{at}.{key}"), "is not a deliverable field");
        }
    }
    let before = errors.0.len();
    let id = errors.required_text(map, at, "id", 64);
    if let Some(id) = &id
        && !valid_id(id)
    {
        errors.add(
            format!("{at}.id"),
            "must be lower-case letters and digits in words joined by -",
        );
    }
    let description = errors.required_text(map, at, "description", 500);
    let kind = match map.get("type").map(Value::as_str) {
        Some(Some("file")) => Some(Kind::File),
        Some(Some("command")) => Some(Kind::Command),
        Some(Some("review")) => Some(Kind::Review),
        None | Some(None) if !map.contains_key("type") => {
            errors.add(format!("{at}.type"), "is required");
            None
        }
        _ => {
            errors.add(format!("{at}.type"), "must be file, command or review");
            None
        }
    };
    let only = |errors: &mut Errors, field: &str, wanted: Kind, name: &str| {
        if kind.is_some_and(|k| k != wanted) && map.contains_key(field) {
            errors.add(
                format!("{at}.{field}"),
                format!("is only allowed on a {name} deliverable"),
            );
        }
    };
    only(errors, "path", Kind::File, "file");
    only(errors, "change", Kind::File, "file");
    only(errors, "command", Kind::Command, "command");
    only(errors, "directory", Kind::Command, "command");
    only(errors, "fails_on_base", Kind::Command, "command");
    only(errors, "paths", Kind::Command, "command");
    let kind = kind?;
    let made = match kind {
        Kind::File => {
            let path = errors.required_text(map, at, "path", 500);
            if let Some(path) = &path
                && !safe_path(path)
            {
                errors.add(
                    format!("{at}.path"),
                    "must be relative to the repository and hold no .. segment",
                );
            }
            let change = errors.required_text(map, at, "change", 500);
            if let Some(change) = &change
                && !["created", "modified", "any"].contains(&change.as_str())
            {
                errors.add(format!("{at}.change"), "must be created, modified or any");
            }
            Deliverable::File {
                id: id?,
                description: description?,
                path: path?,
                change: change?,
            }
        }
        Kind::Command => {
            let command = errors.required_text(map, at, "command", 1000);
            let directory = match map.get("directory") {
                None => Some(".".to_owned()),
                Some(v) => errors.text(at, "directory", v, 500).inspect(|d| {
                    if !safe_path(d) {
                        errors.add(
                            format!("{at}.directory"),
                            "must be relative to the repository and hold no .. segment",
                        );
                    }
                }),
            };
            let fails_on_base = match map.get("fails_on_base") {
                None => Some(None),
                Some(Value::Bool(b)) => Some(Some(*b)),
                Some(_) => {
                    errors.add(format!("{at}.fails_on_base"), "must be true or false");
                    None
                }
            };
            let paths = command_paths(errors, at, map, fails_on_base.flatten());
            Deliverable::Command {
                id: id?,
                description: description?,
                command: command?,
                directory: directory?,
                fails_on_base: fails_on_base?,
                paths,
            }
        }
        Kind::Review => Deliverable::Review {
            id: id?,
            description: description?,
        },
    };
    (errors.0.len() == before).then_some(made)
}

/// A command deliverable's `paths`, when given: when `fails_on_base` is true, at least one canonical
/// repository-relative file. A problem goes to `errors`.
fn command_paths(
    errors: &mut Errors,
    at: &str,
    map: &Map<String, Value>,
    fails_on_base: Option<bool>,
) -> Option<Vec<String>> {
    let fails_on_base = fails_on_base == Some(true);
    let field = format!("{at}.paths");
    let Some(value) = map.get("paths") else {
        if fails_on_base {
            errors.add(
                field,
                "must contain at least one path when fails_on_base is true",
            );
        }
        return None;
    };
    let Some(items) = value.as_array() else {
        errors.add(field, "must be a list");
        return None;
    };
    if items.len() > MAX_PATHS {
        errors.add(&field, format!("must hold at most {MAX_PATHS} paths"));
    }
    if fails_on_base && items.is_empty() {
        errors.add(
            &field,
            "must contain at least one path when fails_on_base is true",
        );
    }
    let mut paths = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(p) if !php_blank(p) && p.chars().count() <= 500 && safe_path(p) => {
                if let Some(reason) = canonical_violation(p) {
                    errors.add(format!("{field}.{i}"), format!("{p} {reason}"));
                }
                paths.push(p.to_owned());
            }
            _ => errors.add(
                format!("{field}.{i}"),
                "must be a repository-relative path of at most 500 characters with no .. segment",
            ),
        }
    }
    Some(paths)
}

/// Lower-case letters and digits in words joined by single dashes.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Not absolute and no `..` segment.
fn safe_path(path: &str) -> bool {
    !path.starts_with('/') && !path.split('/').any(|segment| segment == "..")
}

/// The check reads a stored path as given, so an empty or `.` segment is refused rather than normalized.
fn canonical_violation(path: &str) -> Option<String> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().all(|s| !s.is_empty() && *s != ".") {
        return None;
    }
    let canonical: Vec<&str> = segments
        .into_iter()
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    Some(if canonical.is_empty() {
        "must name a repository-relative file".to_owned()
    } else {
        format!(
            "is not canonical; use the canonical repository-relative path {}",
            canonical.join("/")
        )
    })
}

/// A value Laravel's `required` refuses: empty or only blanks.
pub(crate) fn php_blank(s: &str) -> bool {
    s.trim_matches([' ', '\t', '\n', '\r', '\0', '\x0B'])
        .is_empty()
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
        match map.get(key) {
            None | Some(Value::Null) => {
                self.add(format!("{at}.{key}"), "is required");
                None
            }
            Some(v) => {
                let text = self.text(at, key, v, max)?;
                if php_blank(&text) {
                    self.add(format!("{at}.{key}"), "is required");
                    return None;
                }
                Some(text)
            }
        }
    }

    /// A string of at most `max` characters.
    pub(crate) fn text(&mut self, at: &str, key: &str, v: &Value, max: usize) -> Option<String> {
        let field = if at.is_empty() {
            key.to_owned()
        } else {
            format!("{at}.{key}")
        };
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
        Refusal::validation(message).with_details(serde_json::json!({ "fields": fields }))
    }

    pub(crate) fn finish(self) -> Result<(), Refusal> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(self.refusal())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields(value: &Value) -> Vec<String> {
        let refusal = Deliverable::parse_list(value).expect_err("refused");
        assert_eq!(refusal.code, "validation_failed");
        refusal.details.unwrap()["fields"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    #[test]
    fn each_type_keeps_its_own_fields_and_defaults() {
        let list = Deliverable::parse_list(&json!([
            {"id": "a-file", "type": "file", "description": "The table.", "path": "src/a.rs", "change": "created"},
            {"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"},
            {"id": "red", "type": "command", "description": "Fails first.", "command": "cargo test a", "directory": "crates/a",
             "fails_on_base": true, "paths": ["crates/a/tests/a.rs"]},
            {"id": "look", "type": "review", "description": "Reads well."},
        ]))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&list).unwrap(),
            json!([
                {"type": "file", "id": "a-file", "description": "The table.", "path": "src/a.rs", "change": "created"},
                {"type": "command", "id": "tests", "description": "Tests pass.", "command": "cargo test", "directory": "."},
                {"type": "command", "id": "red", "description": "Fails first.", "command": "cargo test a", "directory": "crates/a",
                 "fails_on_base": true, "paths": ["crates/a/tests/a.rs"]},
                {"type": "review", "id": "look", "description": "Reads well."},
            ])
        );
        let stored = serde_json::to_string(&list).unwrap();
        assert_eq!(Deliverable::from_stored(&stored).unwrap(), list);
    }

    #[test]
    fn fields_of_another_type_are_refused() {
        assert_eq!(
            fields(
                &json!([{"id": "a", "type": "review", "description": "d", "path": "x", "command": "y"}])
            ),
            ["deliverables.0.command", "deliverables.0.path"]
        );
        assert_eq!(
            fields(
                &json!([{"id": "a", "type": "file", "description": "d", "path": "x", "change": "any", "fails_on_base": false}])
            ),
            ["deliverables.0.fails_on_base"]
        );
    }

    #[test]
    fn required_fields_and_formats_are_checked() {
        assert_eq!(
            fields(
                &json!([{"id": "Not_Valid", "type": "file", "description": " ", "path": "/abs", "change": "gone", "extra": 1}])
            ),
            [
                "deliverables.0.change",
                "deliverables.0.description",
                "deliverables.0.extra",
                "deliverables.0.id",
                "deliverables.0.path",
            ]
        );
        assert_eq!(
            fields(&json!([{"id": "a", "type": "magic", "description": "d"}])),
            ["deliverables.0.type"]
        );
        assert_eq!(
            fields(&json!([{"id": "a", "type": "command", "description": "d"}])),
            ["deliverables.0.command"]
        );
        assert_eq!(fields(&json!({"id": "a"})), ["deliverables"]);
        assert_eq!(
            fields(
                &json!([{"id": "a", "type": "file", "description": "d", "path": "src/../x", "change": "any"}])
            ),
            ["deliverables.0.path"]
        );
    }

    #[test]
    fn ids_are_unique_within_a_list() {
        let refusal = Deliverable::parse_list(&json!([
            {"id": "a", "type": "review", "description": "one"},
            {"id": "a", "type": "review", "description": "two"},
        ]))
        .expect_err("refused");
        assert!(
            refusal.message.contains("Repeated: a."),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn fails_on_base_needs_canonical_paths() {
        let base = |extra: Value| {
            let mut d = json!({"id": "red", "type": "command", "description": "d", "command": "c", "fails_on_base": true});
            d.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!([d])
        };
        assert_eq!(fields(&base(json!({}))), ["deliverables.0.paths"]);
        assert_eq!(
            fields(&base(json!({"paths": []}))),
            ["deliverables.0.paths"]
        );
        let refusal = Deliverable::parse_list(&base(json!({"paths": ["./tests/a.rs"]})))
            .expect_err("refused");
        assert!(
            refusal
                .message
                .contains("use the canonical repository-relative path tests/a.rs")
        );
        assert_eq!(
            fields(&base(json!({"fails_on_base": "yes", "paths": ["t.rs"]}))),
            ["deliverables.0.fails_on_base"]
        );
    }
}
