//! Request checks that name each field that fails, by its dotted path, as Orbit's form requests do.

use orbit_extension::Refusal;
use serde_json::{Map, Value, json};

/// A Gateway record named by a setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reference {
    /// `projects.slug`.
    Project,
    /// `projects.id`, the numeric ID of the Project whose API slug is `slug`: a panel's source Project.
    ProjectId { slug: String },
    /// `nodes.name`.
    Node,
    /// A registered Conn environment the editing device can access.
    Environment,
}

/// A value that must name an existing row, checked after the rules pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lookup {
    pub path: String,
    pub reference: Reference,
    pub value: String,
}

/// `at.key`, or `key` at the top of the body.
fn join(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    }
}

/// Collects the failures of one request, in the order found.
#[derive(Debug, Default)]
pub(crate) struct Validator {
    errors: Vec<(String, String)>,
    lookups: Vec<Lookup>,
}

impl Validator {
    pub(crate) fn fail(&mut self, path: impl AsRef<str>, message: impl Into<String>) {
        self.errors.push((path.as_ref().to_owned(), message.into()));
    }

    pub(crate) fn error_count(&self) -> usize {
        self.errors.len()
    }

    pub(crate) fn lookup(&mut self, lookup: Lookup) {
        self.lookups.push(lookup);
    }

    /// The existence checks the rules asked for.
    pub(crate) fn take_lookups(&mut self) -> Vec<Lookup> {
        std::mem::take(&mut self.lookups)
    }

    /// Returns 422 `validation.failed` with the messages for each failing path in `details`.
    pub(crate) fn finish(&mut self) -> Result<(), Refusal> {
        let found = std::mem::take(&mut self.errors);
        if found.is_empty() {
            return Ok(());
        }
        let mut errors = Map::new();
        for (path, message) in &found {
            if let Value::Array(messages) = errors.entry(path.clone()).or_insert(json!([])) {
                messages.push(json!(message));
            }
        }
        Err(
            Refusal::new(422, "validation.failed", "The request data is invalid.")
                .with_details(Value::Object(errors)),
        )
    }

    /// The value as a list of at most `max` items.
    pub(crate) fn list<'v>(
        &mut self,
        path: &str,
        value: &'v Value,
        max: usize,
    ) -> Option<&'v Vec<Value>> {
        match value.as_array() {
            None => {
                self.fail(path, format!("The {path} field must be a list."));
                None
            }
            Some(items) if items.len() > max => {
                self.fail(
                    path,
                    format!("The {path} field must not have more than {max} items."),
                );
                None
            }
            Some(items) => Some(items),
        }
    }

    /// The value as a JSON object whose keys are all in `allowed`.
    pub(crate) fn object<'v>(
        &mut self,
        path: &str,
        value: &'v Value,
        allowed: &[&str],
    ) -> Option<&'v Map<String, Value>> {
        let Some(object) = value.as_object() else {
            self.fail(path, format!("The {path} field must be an object."));
            return None;
        };
        if let Some(extra) = object.keys().find(|k| !allowed.contains(&k.as_str())) {
            self.fail(
                format!("{path}.{extra}"),
                format!(
                    "The {path} field must only contain the keys {}.",
                    allowed.join(", ")
                ),
            );
            return None;
        }
        Some(object)
    }

    /// The value as a string of at most `max` characters.
    pub(crate) fn string<'v>(
        &mut self,
        path: &str,
        value: &'v Value,
        max: usize,
    ) -> Option<&'v str> {
        match value.as_str() {
            None => {
                self.fail(path, format!("The {path} field must be a string."));
                None
            }
            Some(s) if s.chars().count() > max => {
                self.fail(
                    path,
                    format!("The {path} field must not be greater than {max} characters."),
                );
                None
            }
            Some(s) => Some(s),
        }
    }

    /// `object[key]` as a string that is not blank and has at most `max` characters.
    pub(crate) fn required_string<'v>(
        &mut self,
        at: &str,
        object: &'v Map<String, Value>,
        key: &str,
        max: usize,
    ) -> Option<&'v str> {
        let path = join(at, key);
        match object.get(key) {
            None | Some(Value::Null) => {
                self.fail(&path, format!("The {path} field is required."));
                None
            }
            Some(Value::String(s)) if s.trim().is_empty() => {
                self.fail(&path, format!("The {path} field is required."));
                None
            }
            Some(value) => self.string(&path, value, max),
        }
    }

    /// `object[key]` as a JSON integer from `min` to `max`.
    pub(crate) fn required_int(
        &mut self,
        at: &str,
        object: &Map<String, Value>,
        key: &str,
        min: i64,
        max: i64,
    ) -> Option<i64> {
        let path = join(at, key);
        match object.get(key) {
            None | Some(Value::Null) => {
                self.fail(&path, format!("The {path} field is required."));
                None
            }
            Some(value) => match value.as_i64() {
                Some(n) if value.is_i64() && (min..=max).contains(&n) => Some(n),
                Some(_) if value.is_i64() => {
                    self.fail(
                        &path,
                        format!("The {path} field must be between {min} and {max}."),
                    );
                    None
                }
                _ => {
                    self.fail(&path, format!("The {path} field must be an integer."));
                    None
                }
            },
        }
    }

    /// `object[key]` as one of `options`.
    pub(crate) fn required_in<'v>(
        &mut self,
        at: &str,
        object: &'v Map<String, Value>,
        key: &str,
        options: &[&str],
    ) -> Option<&'v str> {
        let path = join(at, key);
        match object.get(key).and_then(Value::as_str) {
            Some(s) if options.contains(&s) => Some(s),
            None if object.get(key).is_none_or(Value::is_null) => {
                self.fail(&path, format!("The {path} field is required."));
                None
            }
            _ => {
                self.fail(
                    &path,
                    format!("The {path} field must be one of {}.", options.join(", ")),
                );
                None
            }
        }
    }
}
