pub mod domain;
pub mod instance;
pub mod process;
pub mod project_target;
pub mod schedule;
pub mod steps;

use crate::api::ApiError;
use serde_json::Value;
use std::str::FromStr;

/// Collects field errors and answers them as one `validation.failed` with per-field `details`.
#[derive(Default)]
pub struct Errors(Vec<(String, String)>);

impl Errors {
    pub fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.0.push((field.into(), message.into()));
    }

    /// The member as a string; adds an error when it is missing or not a string.
    pub fn required_str<'a>(&mut self, field: &str, v: &'a Option<Value>) -> Option<&'a str> {
        match v {
            None => {
                self.add(field, "is required");
                None
            }
            Some(v) => self.string(field, v),
        }
    }

    /// The member as a string, or `Some(None)` for `null`, when present; adds an error when it
    /// is neither.
    pub fn nullable_str<'a>(
        &mut self,
        field: &str,
        v: &'a Option<Value>,
    ) -> Option<Option<&'a str>> {
        match v {
            None => None,
            Some(Value::Null) => Some(None),
            Some(v) => self.string(field, v).map(Some),
        }
    }

    /// The member as a string when present; adds an error when it is not a string.
    pub fn optional_str<'a>(&mut self, field: &str, v: &'a Option<Value>) -> Option<&'a str> {
        v.as_ref().and_then(|v| self.string(field, v))
    }

    fn string<'a>(&mut self, field: &str, v: &'a Value) -> Option<&'a str> {
        let s = v.as_str();
        if s.is_none() {
            self.add(field, "must be a string");
        }
        s
    }

    /// A `php_version` or `bun_version` member when present: `Some(None)` for `null`, `Some(Some(minor))` for a
    /// minor `catalog` pins; adds an error for anything else.
    pub fn runtime_minor(
        &mut self,
        field: &str,
        catalog: orbit_proto::runtimes::Catalog<'_>,
        v: &Option<Value>,
    ) -> Option<Option<String>> {
        let v = v.as_ref()?;
        orbit_proto::runtimes::field(catalog, v)
            .map_err(|m| self.add(field, m))
            .ok()
    }

    pub fn parse<T: FromStr<Err = String>>(&mut self, field: &str, s: &str) -> Option<T> {
        s.parse().map_err(|m| self.add(field, m)).ok()
    }

    pub fn finish(self) -> Result<(), ApiError> {
        if self.0.is_empty() {
            return Ok(());
        }
        Err(ApiError::validation_errors(self.0))
    }
}

/// Marks an internal request from the MCP dispatcher.
#[derive(Clone, Copy)]
pub struct ToolCall;

/// Orbit's slug: lowercase letters and digits, words joined by single hyphens, at most 63.
pub fn database_slug(slug: &str) -> bool {
    (1..=63).contains(&slug.len())
        && slug.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}
