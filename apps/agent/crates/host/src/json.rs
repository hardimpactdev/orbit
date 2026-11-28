//! `json.ensure`: keys of one JSON file, each present with a value or absent. Lifted from the JSON merges of
//! `instance.prepare`, for any file and key. It writes through the same guards as `file.ensure`.

use std::fmt;

use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::fs;
use crate::{absolute, invalid, parse, Failure, Owner, System};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    /// The owner and mode the file must have, also when this order makes it.
    owner: Owner,
    /// Each key's desired state, in order.
    keys: Vec<Key>,
}

/// One key, named by a JSON Pointer (RFC 6901) through objects only, such as `/editor/fontSize`.
#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Key {
    Present { pointer: String, value: Value },
    Absent { pointer: String },
}

impl Key {
    fn pointer(&self) -> &str {
        match self {
            Self::Present { pointer, .. } | Self::Absent { pointer } => pointer,
        }
    }
}

/// Converges each key of the file and answers how many changes it made: one per key set or removed, and one for an owner
/// or mode repaired on a file whose keys already hold. A repeat answers `0`. A missing file is made as an object when a
/// key must be present; a missing object on a key's path is made. Keys the order does not name keep their values and
/// order. When a key changes, the file is written again as two-space JSON with a final line break; otherwise its bytes stay.
///
/// # Errors
///
/// `host.input_invalid` for an input outside the admitted shape, `json.file_invalid` for a file that is not one JSON
/// object without a repeated key, `json.path_conflict` for a key whose path passes a value that is not an object, and
/// `json.ensure_failed` for a link or other non-file at the path and any failed read, write or read-back. Every refusal
/// comes before the first write.
pub fn json_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    if !absolute(&input.path) || !input.owner.valid() || input.keys.is_empty() {
        return Err(invalid("json"));
    }
    let pointers = input.keys.iter().map(|key| tokens(key.pointer()).ok_or_else(|| invalid("key pointer"))).collect::<Result<Vec<_>, _>>()?;
    // A key named twice, or inside another named key, has no one desired state.
    for (index, one) in pointers.iter().enumerate() {
        if pointers[index + 1..].iter().any(|other| one.starts_with(other) || other.starts_with(one)) {
            return Err(invalid("a key named twice or inside another"));
        }
    }
    let failed = |detail: String| Failure::new("json.ensure_failed", detail);
    let ids = input.owner.ids(system, "json.ensure_failed")?;
    let dest = system.path(&input.path);
    let held = fs::read(&dest).map_err(|error| failed(format!("{}: {error}", input.path)))?;
    let mut document = match &held {
        Some((bytes, _)) => match serde_json::from_slice::<Strict>(bytes) {
            Ok(Strict(Value::Object(object))) => object,
            Ok(_) => return Err(Failure::new("json.file_invalid", format!("{} is not a JSON object", input.path))),
            Err(error) => return Err(Failure::new("json.file_invalid", format!("{}: {error}", input.path))),
        },
        None => Map::new(),
    };
    let mut changes = 0;
    for (key, path) in input.keys.iter().zip(&pointers) {
        let conflict = || Failure::new("json.path_conflict", format!("{} {} passes a value that is not an object", input.path, key.pointer()));
        changes += u32::from(converge(&mut document, path, key).map_err(|()| conflict())?);
    }
    let bytes = match (&held, changes) {
        (None, 0) => return Ok(0),
        (Some((bytes, _)), 0) => bytes.clone(),
        _ => {
            let mut text = serde_json::to_vec_pretty(&document).map_err(|error| failed(error.to_string()))?;
            text.push(b'\n');
            text
        }
    };
    let rewritten = fs::ensure(&dest, &bytes, ids).map_err(|error| failed(format!("{}: {error}", input.path)))?;
    match fs::read(&dest).map_err(|error| failed(error.to_string()))? {
        Some((current, current_ids)) if current == bytes && current_ids == ids => {}
        _ => return Err(failed(format!("{} read-back", input.path))),
    }
    Ok(if changes == 0 { u32::from(rewritten) } else { changes })
}

/// The tokens of a JSON Pointer that names a key below the top: `/` first, no empty token, and `~` only as `~0` or `~1`.
fn tokens(pointer: &str) -> Option<Vec<String>> {
    let rest = pointer.strip_prefix('/')?;
    rest.split('/')
        .map(|token| {
            let mut name = String::with_capacity(token.len());
            let mut chars = token.chars();
            while let Some(char) = chars.next() {
                match char {
                    '~' => name.push(match chars.next()? {
                        '0' => '~',
                        '1' => '/',
                        _ => return None,
                    }),
                    other => name.push(other),
                }
            }
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

/// Puts one key in its state and answers whether the document changed; `Err` when its path passes a value that is not an
/// object. A present key keeps its place among its siblings, and a removed one leaves theirs as they were.
fn converge(object: &mut Map<String, Value>, path: &[String], key: &Key) -> Result<bool, ()> {
    let (last, parents) = path.split_last().ok_or(())?;
    let mut object = object;
    for name in parents {
        if matches!(key, Key::Absent { .. }) && !object.contains_key(name) {
            return Ok(false);
        }
        object = match object.entry(name.clone()).or_insert_with(|| Value::Object(Map::new())) {
            Value::Object(inner) => inner,
            _ => return Err(()),
        };
    }
    Ok(match key {
        Key::Present { value, .. } if object.get(last) == Some(value) => false,
        Key::Present { value, .. } => {
            object.insert(last.clone(), value.clone());
            true
        }
        Key::Absent { .. } => object.shift_remove(last).is_some(),
    })
}

/// A JSON value read so that an object with a repeated key fails: a rewrite would keep only one of them.
struct Strict(Value);

impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor).map(Strict)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(value).map(Value::Number).ok_or_else(|| E::custom("a number JSON cannot hold"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(Strict(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if object.contains_key(&name) {
                return Err(de::Error::custom(format!("the key {name:?} is repeated")));
            }
            let Strict(value) = map.next_value()?;
            object.insert(name, value);
        }
        Ok(Value::Object(object))
    }
}
