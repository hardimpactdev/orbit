use super::Errors;
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::fmt;

/// Validates a `health_check` member against the shared [`orbit_proto::HealthCheck`] rule. The API
/// refuses a member it does not know; the stored and sent type ignores one, so versions can differ.
pub fn check_health_check(e: &mut Errors, field: &str, h: &Value) {
    let known = h.as_object().is_some_and(|members| {
        members
            .keys()
            .all(|name| matches!(name.as_str(), "command" | "timeout_seconds"))
    });
    let valid = known
        && serde_json::from_value::<orbit_proto::HealthCheck>(h.clone())
            .ok()
            .is_some_and(|hc| hc.validate().is_ok());
    if !valid {
        e.add(
            field,
            "is {command: 1 to 64 arguments, timeout_seconds?: 1 to 120}",
        );
    }
}

/// A JSON value whose objects have no duplicate member names.
pub struct StrictValue(pub Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictVisitor).map(StrictValue)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(StrictValue(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Value::Array(items))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let StrictValue(v) = map.next_value()?;
            if out.insert(key, v).is_some() {
                return Err(serde::de::Error::custom(
                    "the request body contains duplicate object keys",
                ));
            }
        }
        Ok(Value::Object(out))
    }
}

pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=63).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0] != b'-'
        && b[b.len() - 1] != b'-'
}

/// Why a path that breaks [`orbit_proto::is_canonical_path`] is refused.
pub const CANONICAL_PATH: &str = "must be a canonical absolute path (no empty, . or .. segment, no trailing slash) of at most 4096 bytes without control characters";

pub fn has_line_break_or_nul(s: &str) -> bool {
    s.contains(['\0', '\r', '\n'])
}

pub fn valid_env_name(n: &str) -> bool {
    let mut chars = n.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Canonical absolute paths: unique, no `.`/`..`/empty segments, no trailing `/`, no
/// control characters, at most 4096 bytes each and 64 in all.
pub fn check_mount_paths(e: &mut Errors, field: &str, v: &Value) {
    let Some(paths) = v.as_array().filter(|p| p.len() <= 64) else {
        e.add(field, "must be a list of at most 64 unique absolute paths");
        return;
    };
    let mut seen = Vec::new();
    for p in paths {
        let ok = p.as_str().is_some_and(orbit_proto::is_canonical_path);
        if !ok {
            e.add(
                field,
                "must be canonical absolute paths of at most 4096 bytes without control characters",
            );
            return;
        }
        if seen.contains(&p) {
            e.add(field, "must be unique");
            return;
        }
        seen.push(p);
    }
}

/// A Debian package name, as the agent takes it.
pub fn valid_package(name: &str) -> bool {
    (2..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
        && name.bytes().any(|b| b.is_ascii_lowercase())
}
